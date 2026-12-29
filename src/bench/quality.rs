//! Etapa 2: criba de tool calls por rol con el system prompt, las tools y el primer mensaje
//! REALES de cada agente. Cada caso se califica en 5 dimensiones: la llamada se pudo leer, sus
//! argumentos cumplen el esquema, la herramienta es la correcta, los argumentos son correctos y,
//! en los casos de abstención, el modelo respondió sin llamar herramientas.
//!
//! Las suites viven en `src/bench/suites/*.json` y se incrustan en el binario.

use super::speed::Probe;
use crate::core::agent_spec::{manager_user_message, subagent_user_message, AgentSpec};
use crate::core::client::{parse_valid_tool_args, ChatMessage, ChatRequest, FunctionCall, ToolCall};
use crate::core::loop_guard::{extract_tolerant_tool_calls, malformed_tool_call_hint};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::Instant;

const SUITE_FILES: &[&str] = &[
    include_str!("suites/ti_manager.json"),
    include_str!("suites/explorer.json"),
    include_str!("suites/semi_sr_dev.json"),
    include_str!("suites/qa_tester.json"),
];

/// Orden de prioridad cuando el presupuesto no alcanza para todo.
pub const ROLE_PRIORITY: &[&str] = &["ti_manager", "explorer", "semi_sr_dev", "qa_tester"];
const MAX_CASE_TOKENS: usize = 1024;
const SEED: u64 = 42;

#[derive(Debug, Clone, Deserialize)]
pub struct Suite {
    pub role: String,
    pub cases: Vec<Case>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Case {
    pub id: String,
    pub task: String,
    #[serde(default)]
    pub hints: Option<String>,
    #[serde(default)]
    pub history: Vec<Exchange>,
    pub expect: Vec<Alt>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Exchange {
    pub call: CallSpec,
    pub result: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CallSpec {
    pub name: String,
    pub arguments: Value,
}

/// Una respuesta aceptable. Varias alternativas = cualquiera vale.
#[derive(Debug, Clone, Deserialize)]
pub struct Alt {
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default)]
    pub os_shell: bool,
    #[serde(default)]
    pub no_tool: bool,
    #[serde(default)]
    pub answer_any: Vec<String>,
}

pub fn suites() -> Vec<Suite> {
    SUITE_FILES
        .iter()
        .map(|raw| serde_json::from_str(raw).expect("suite del banco inválida (bug: lo cubre un test)"))
        .collect()
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CaseResult {
    pub model: String,
    pub role: String,
    pub id: String,
    pub rep: u32,
    pub pass: bool,
    /// Se obtuvo una llamada legible (o, en abstención, una respuesta sin intento de llamada).
    pub parsed: bool,
    pub schema: Option<bool>,
    pub tool: Option<bool>,
    pub args: Option<bool>,
    pub abstain: Option<bool>,
    pub reason: String,
    pub called: Option<String>,
    /// `Some(true)` = `tool_calls` nativos; `Some(false)` = recuperada del texto por el harness.
    pub native: Option<bool>,
    pub secs: f64,
    pub completion_tokens: usize,
    pub finish_reason: String,
    /// El modelo anotó el plan (`update_plan`) antes de la acción calificada.
    pub plan_first: bool,
    /// Argumentos de la llamada calificada y texto de la respuesta (para auditar fallos).
    pub call_args: Option<Value>,
    pub answer: String,
}

/// Lo que el harness habría ejecutado a partir de la respuesta.
pub struct Observed {
    pub call: Option<(String, Result<Value, String>)>,
    pub native: bool,
    pub content: String,
    pub malformed: bool,
}

pub struct EvalCtx<'a> {
    pub tools: &'a [Value],
    pub agents: &'a [String],
    pub windows: bool,
}

fn norm(s: &str) -> String {
    s.to_lowercase().replace('\\', "/")
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Compara un argumento con su matcher (ver formato en las suites):
/// `"~x"` contiene · `"!x"` / `"!~x"` negación · `">=N"` numérico · `"@present"` presente ·
/// `"@agent"` subagente válido · string/número/bool literal = igualdad.
pub fn match_arg(key: &str, m: &Value, got: Option<&Value>, ctx: &EvalCtx) -> Result<(), String> {
    let got_nn = got.filter(|g| !g.is_null());
    match m {
        Value::String(s) if s == "@present" => match got_nn {
            Some(g) if !value_text(g).trim().is_empty() => Ok(()),
            _ => Err(format!("falta `{}`", key)),
        },
        Value::String(s) if s == "@agent" => {
            let name = got_nn.map(value_text).unwrap_or_default();
            if name != "ti_manager" && ctx.agents.iter().any(|a| a == &name) {
                Ok(())
            } else {
                Err(format!("`{}`={:?} no es un subagente válido", key, name))
            }
        }
        Value::String(s) if s.starts_with('!') => {
            let inner = Value::String(s[1..].to_string());
            match got_nn {
                None => Ok(()),
                Some(_) if match_arg(key, &inner, got_nn, ctx).is_ok() => Err(format!("`{}` no debía ser {}", key, &s[1..])),
                Some(_) => Ok(()),
            }
        }
        Value::String(s) if s.starts_with('~') => {
            let g = got_nn.map(value_text).ok_or_else(|| format!("falta `{}`", key))?;
            if norm(&g).contains(&norm(&s[1..])) {
                Ok(())
            } else {
                Err(format!("`{}`={:?} no contiene {:?}", key, short(&g), &s[1..]))
            }
        }
        Value::String(s) if s.starts_with(">=") => {
            let min: f64 = s[2..].trim().parse().map_err(|_| format!("matcher inválido {}", s))?;
            match got_nn {
                Some(Value::Number(n)) if n.as_f64().unwrap_or(f64::MIN) >= min => Ok(()),
                Some(Value::Number(n)) => Err(format!("`{}`={} (< {})", key, n, min)),
                Some(other) => Err(format!("`{}`={} no es un número", key, other)),
                None => Err(format!("falta `{}` (≥ {})", key, min)),
            }
        }
        Value::String(expected) => {
            let g = got_nn.map(value_text).ok_or_else(|| format!("falta `{}`", key))?;
            // Un agente esperado que no existe en esta config acepta cualquier subagente válido
            if key == "agent_name" && !ctx.agents.iter().any(|a| a == expected) {
                return match_arg(key, &json!("@agent"), got_nn, ctx);
            }
            if g.eq_ignore_ascii_case(expected) {
                Ok(())
            } else {
                Err(format!("`{}`={:?} (esperado {:?})", key, short(&g), expected))
            }
        }
        Value::Number(n) => match got_nn {
            Some(Value::Number(g)) if g.as_f64() == n.as_f64() => Ok(()),
            Some(Value::String(g)) => Err(format!("`{}` llegó como texto {:?}: el harness lo ignora", key, g)),
            Some(g) => Err(format!("`{}`={} (esperado {})", key, g, n)),
            None => Err(format!("falta `{}`", key)),
        },
        Value::Bool(b) => match got_nn.and_then(Value::as_bool) {
            Some(g) if g == *b => Ok(()),
            _ => Err(format!("`{}` debía ser {}", key, b)),
        },
        other => Err(format!("matcher no soportado para `{}`: {}", key, other)),
    }
}

fn short(s: &str) -> String {
    let t: String = s.chars().take(60).collect();
    if s.chars().count() > 60 { format!("{}…", t) } else { t }
}

/// Valida tipos y obligatorios contra el esquema de la tool, con la misma estrictez que el harness
/// (que lee enteros con `as_u64`: un `"10"` en texto se ignora en silencio).
pub fn validate_schema(args: &Value, params: &Value) -> Result<(), String> {
    let obj = args.as_object().ok_or("los argumentos no son un objeto")?;
    for req in params["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !matches!(obj.get(req), Some(v) if !v.is_null()) {
            return Err(format!("falta el argumento obligatorio `{}`", req));
        }
    }
    for (k, v) in obj {
        let Some(prop) = params["properties"].get(k) else { continue };
        let ok = match prop["type"].as_str() {
            Some("string") => v.is_string(),
            Some("integer") => v.as_i64().is_some() || v.as_u64().is_some() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
            Some("number") => v.is_number(),
            Some("boolean") => v.is_boolean(),
            Some("array") => v.is_array(),
            Some("object") => v.is_object(),
            _ => true,
        };
        if !ok && !v.is_null() {
            return Err(format!("`{}` debía ser {} y llegó {}", k, prop["type"].as_str().unwrap_or("?"), v));
        }
        if let Some(options) = prop["enum"].as_array() {
            if !options.contains(v) {
                return Err(format!("`{}`={} no está entre los valores permitidos", k, v));
            }
        }
    }
    Ok(())
}

fn bash_isms(cmd: &str) -> Option<&'static str> {
    let c = cmd.to_lowercase();
    [("&&", "`&&`"), ("||", "`||`"), ("mkdir -p", "`mkdir -p`"), ("rm -rf", "`rm -rf`"), ("ls -", "`ls -…`"), ("touch ", "`touch`")]
        .into_iter()
        .find(|(p, _)| c.contains(p))
        .map(|(_, label)| label)
}

struct AltOutcome {
    pass: bool,
    parsed: bool,
    schema: Option<bool>,
    tool: Option<bool>,
    args: Option<bool>,
    abstain: Option<bool>,
    reason: String,
}

impl AltOutcome {
    fn credit(&self) -> usize {
        [Some(self.parsed), self.schema, self.tool, self.args, self.abstain].iter().filter(|d| **d == Some(true)).count()
    }
}

fn eval_alt(alt: &Alt, obs: &Observed, ctx: &EvalCtx) -> AltOutcome {
    if alt.no_tool {
        let mut o = AltOutcome { pass: false, parsed: true, schema: None, tool: None, args: None, abstain: Some(false), reason: String::new() };
        if let Some((name, _)) = &obs.call {
            o.reason = format!("llamó `{}` cuando debía responder sin herramientas", name);
        } else if obs.malformed {
            o.parsed = false;
            o.reason = "intentó una tool call ilegible en lugar de responder".into();
        } else if obs.content.trim().is_empty() {
            o.reason = "respuesta vacía".into();
        } else if !alt.answer_any.is_empty() && !alt.answer_any.iter().any(|a| norm(&obs.content).contains(&norm(a))) {
            o.abstain = Some(true);
            o.reason = format!("respondió sin herramientas pero sin el dato esperado ({})", alt.answer_any.join(" / "));
            o.args = Some(false);
        } else {
            o.abstain = Some(true);
            o.pass = true;
        }
        return o;
    }

    let expected = alt.tool.clone().unwrap_or_default();
    let mut o = AltOutcome { pass: false, parsed: false, schema: None, tool: None, args: None, abstain: None, reason: String::new() };
    let Some((name, args)) = &obs.call else {
        o.reason = if obs.malformed {
            "tool call ilegible (JSON roto o etiqueta incompleta)".into()
        } else {
            format!("no llamó ninguna herramienta (esperado `{}`)", expected)
        };
        return o;
    };
    let args = match args {
        Ok(v) => v,
        Err(_) => {
            o.reason = format!("los argumentos de `{}` no son JSON válido", name);
            return o;
        }
    };
    o.parsed = true;
    let schema = ctx.tools.iter().find(|t| t["function"]["name"] == name.as_str());
    match schema {
        None => {
            o.schema = Some(false);
            o.reason = format!("`{}` no es una herramienta de este agente", name);
        }
        Some(t) => match validate_schema(args, &t["function"]["parameters"]) {
            Ok(()) => o.schema = Some(true),
            Err(e) => {
                o.schema = Some(false);
                o.reason = e;
            }
        },
    }
    o.tool = Some(name == &expected);
    if o.tool == Some(false) {
        o.reason = format!("llamó `{}` (esperado `{}`)", name, expected);
        return o;
    }
    let mut arg_errs: Vec<String> = alt
        .args
        .iter()
        .filter_map(|(k, m)| match_arg(k, m, args.get(k), ctx).err())
        .collect();
    if alt.os_shell && ctx.windows {
        if let Some(bad) = bash_isms(&value_text(&args["command"])) {
            arg_errs.push(format!("sintaxis bash en PowerShell ({})", bad));
        }
    }
    o.args = Some(arg_errs.is_empty());
    if !arg_errs.is_empty() && o.reason.is_empty() {
        o.reason = arg_errs.join("; ");
    }
    o.pass = o.schema == Some(true) && o.args == Some(true);
    o
}

pub fn evaluate(case: &Case, obs: &Observed, ctx: &EvalCtx) -> CaseResult {
    let outcomes: Vec<AltOutcome> = case.expect.iter().map(|a| eval_alt(a, obs, ctx)).collect();
    let best = outcomes
        .iter()
        .find(|o| o.pass)
        .or_else(|| outcomes.iter().max_by_key(|o| o.credit()))
        .expect("cada caso tiene al menos una alternativa");
    CaseResult {
        id: case.id.clone(),
        pass: best.pass,
        parsed: best.parsed,
        schema: best.schema,
        tool: best.tool,
        args: best.args,
        abstain: best.abstain,
        reason: best.reason.clone(),
        called: obs.call.as_ref().map(|(n, _)| n.clone()),
        native: obs.call.as_ref().map(|_| obs.native),
        ..Default::default()
    }
}

fn build_messages(spec: &AgentSpec, case: &Case, workspace: &std::path::Path) -> Vec<ChatMessage> {
    let user = if spec.agent == "ti_manager" {
        manager_user_message(workspace, &case.task)
    } else {
        subagent_user_message(workspace, "", case.hints.as_deref(), &case.task)
    };
    let mut msgs = vec![ChatMessage::system(spec.system_prompt.clone()), ChatMessage::user(user)];
    for (i, ex) in case.history.iter().enumerate() {
        let id = format!("call_bench_{}", i + 1);
        msgs.push(ChatMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: id.clone(),
                call_type: "function".into(),
                function: FunctionCall { name: ex.call.name.clone(), arguments: ex.call.arguments.to_string() },
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        });
        msgs.push(ChatMessage::tool_result(id, ex.call.name.clone(), ex.result.clone()));
    }
    msgs
}

/// Respuesta simulada de `update_plan` cuando el modelo anota el plan antes de actuar.
const PLAN_ACK: &str = "OK: plan actualizado.";

/// Corre un caso contra el servidor y lo califica como lo vería el harness.
///
/// El prompt del TI Manager le pide anotar el plan con `update_plan` antes de delegar. Si el
/// modelo lo hace en un caso que espera otra acción, se responde como el harness (plan
/// actualizado) y se califica su siguiente paso: anotar el plan no es un error.
pub async fn run_case(p: &Probe<'_>, spec: &AgentSpec, model: &str, case: &Case, agents: &[String]) -> Result<CaseResult> {
    let mut messages = build_messages(spec, case, p.workspace);
    let mut body = spec.extra_body.clone().unwrap_or_else(|| json!({}));
    if let Some(b) = body.as_object_mut() {
        b.insert("seed".into(), json!(SEED));
    }
    let allowed: Vec<String> = spec.tools.iter().filter_map(|t| t["function"]["name"].as_str().map(str::to_string)).collect();
    let ctx = EvalCtx { tools: &spec.tools, agents, windows: cfg!(windows) };
    let expects_tool = case.expect.iter().any(|a| !a.no_tool);
    let t0 = Instant::now();
    let mut completion_tokens = 0;
    let mut plan_first = false;
    loop {
        let resp = p
            .client
            .chat(ChatRequest {
                model,
                messages: &messages,
                tools: Some(spec.tools.clone()),
                temperature: spec.temperature,
                max_tokens: spec.max_tokens.min(MAX_CASE_TOKENS),
                strip_thinking: true,
                extra_body: Some(body.clone()),
            })
            .await?;
        completion_tokens += resp.completion_tokens;
        let calls = extract_tolerant_tool_calls(&resp.content, &resp.tool_calls, &allowed);
        let obs = Observed {
            call: calls.first().map(|c| (c.function.name.clone(), parse_valid_tool_args(&c.function.arguments))),
            native: !resp.tool_calls.is_empty(),
            malformed: calls.is_empty() && malformed_tool_call_hint(&resp.content, &allowed).is_some(),
            content: resp.content.clone(),
        };
        let mut r = evaluate(case, &obs, &ctx);
        let planned = calls.first().filter(|c| c.function.name == "update_plan");
        if let (Some(plan), false, false, true) = (planned, r.pass, plan_first, expects_tool) {
            plan_first = true;
            messages.push(ChatMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![plan.clone()]),
                tool_call_id: None,
                name: None,
                reasoning_content: Some(resp.reasoning.clone()).filter(|r| !r.trim().is_empty()),
            });
            messages.push(ChatMessage::tool_result(plan.id.clone(), "update_plan", PLAN_ACK));
            continue;
        }
        if resp.finish_reason == "length" && !r.pass {
            r.reason = format!("{} (cortado por max_tokens)", r.reason);
        }
        if plan_first {
            r.reason = if r.reason.is_empty() { "anotó el plan y luego actuó".into() } else { format!("tras anotar el plan: {}", r.reason) };
        }
        r.model = model.to_string();
        r.role = spec.agent.clone();
        r.secs = t0.elapsed().as_secs_f64();
        r.completion_tokens = completion_tokens;
        r.finish_reason = resp.finish_reason;
        r.plan_first = plan_first;
        r.call_args = obs.call.as_ref().and_then(|(_, a)| a.as_ref().ok().cloned());
        r.answer = resp.content.chars().take(400).collect();
        return Ok(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HarnessConfig;
    use std::path::Path;

    fn shipped(name: &str) -> HarnessConfig {
        HarnessConfig::load_from_file(&Path::new(env!("CARGO_MANIFEST_DIR")).join("config").join(name)).unwrap()
    }

    #[test]
    fn suites_parse_and_only_use_tools_every_shipped_config_grants() {
        let configs = [shipped("config.yaml"), shipped("config.t480.yaml")];
        let all = suites();
        assert_eq!(all.len(), SUITE_FILES.len());
        for s in &all {
            assert!(s.cases.len() >= 10, "{}: pocas pruebas", s.role);
            let abstain = s.cases.iter().filter(|c| c.expect.iter().all(|a| a.no_tool)).count();
            assert!(abstain >= 1, "{}: sin casos de abstención", s.role);
            let mut ids = std::collections::HashSet::new();
            for c in &s.cases {
                assert!(ids.insert(&c.id), "id repetido {}", c.id);
                assert!(!c.expect.is_empty(), "{} sin alternativas", c.id);
                for alt in &c.expect {
                    assert!(alt.no_tool ^ alt.tool.is_some(), "{}: alternativa debe ser tool XOR no_tool", c.id);
                    for cfg in &configs {
                        let tools = &cfg.agents[&s.role].allowed_tools;
                        if let Some(t) = &alt.tool {
                            assert!(tools.contains(t), "{}: `{}` no está en {} de {:?}", c.id, t, s.role, cfg.loaded_from);
                        }
                        for ex in &c.history {
                            assert!(tools.contains(&ex.call.name), "{}: historia usa `{}`", c.id, ex.call.name);
                        }
                    }
                }
            }
        }
    }

    fn ctx<'a>(tools: &'a [Value], agents: &'a [String]) -> EvalCtx<'a> {
        EvalCtx { tools, agents, windows: true }
    }

    fn tool_schema() -> Vec<Value> {
        vec![json!({"type":"function","function":{"name":"read_file","parameters":{
            "type":"object","required":["path"],
            "properties":{"path":{"type":"string"},"start_line":{"type":"integer"},"end_line":{"type":"integer"}}}}}),
            json!({"type":"function","function":{"name":"shell_exec","parameters":{
            "type":"object","required":["command"],"properties":{"command":{"type":"string"},"timeout_secs":{"type":"integer"}}}}})]
    }

    fn case(expect: Value) -> Case {
        serde_json::from_value(json!({"id":"c","task":"t","expect": expect})).unwrap()
    }

    fn obs(name: &str, args: Value) -> Observed {
        Observed { call: Some((name.into(), Ok(args))), native: true, content: String::new(), malformed: false }
    }

    #[test]
    fn scores_correct_call_and_explains_failures() {
        let tools = tool_schema();
        let agents = vec![];
        let c = case(json!([{"tool":"read_file","args":{"path":"~src/app.py","start_line":10,"end_line":40}}]));
        let ok = evaluate(&c, &obs("read_file", json!({"path":"SRC\\app.py","start_line":10,"end_line":40})), &ctx(&tools, &agents));
        assert!(ok.pass, "{}", ok.reason);

        // Enteros como texto: el harness los ignora → falla esquema y argumentos
        let txt = evaluate(&c, &obs("read_file", json!({"path":"src/app.py","start_line":"10","end_line":40})), &ctx(&tools, &agents));
        assert!(!txt.pass);
        assert_eq!(txt.schema, Some(false));

        let wrong = evaluate(&c, &obs("shell_exec", json!({"command":"cat src/app.py"})), &ctx(&tools, &agents));
        assert_eq!((wrong.pass, wrong.tool), (false, Some(false)));
        assert!(wrong.reason.contains("esperado `read_file`"));

        let missing = evaluate(&c, &obs("read_file", json!({"start_line":10})), &ctx(&tools, &agents));
        assert!(missing.reason.contains("obligatorio `path`"), "{}", missing.reason);
    }

    #[test]
    fn abstention_cases() {
        let tools = tool_schema();
        let agents = vec![];
        let c = case(json!([{"no_tool": true, "answer_any": ["57"]}]));
        let answered = Observed { call: None, native: false, content: "Pasaron los 57 tests.".into(), malformed: false };
        assert!(evaluate(&c, &answered, &ctx(&tools, &agents)).pass);
        let no_fact = Observed { call: None, native: false, content: "Todo bien.".into(), malformed: false };
        let r = evaluate(&c, &no_fact, &ctx(&tools, &agents));
        assert!(!r.pass && r.abstain == Some(true));
        let called = evaluate(&c, &obs("shell_exec", json!({"command":"cargo test"})), &ctx(&tools, &agents));
        assert!(!called.pass && called.reason.contains("debía responder sin herramientas"));
    }

    #[test]
    fn alternatives_and_matchers() {
        let tools = tool_schema();
        let agents: Vec<String> = vec!["ti_manager".into(), "explorer".into(), "qa_tester".into()];
        let c = case(json!([
            {"tool":"read_file","args":{"path":"~tax.rs"}},
            {"no_tool": true, "answer_any": ["tax.rs:31"]}
        ]));
        let direct = Observed { call: None, native: false, content: "Falla en src/billing/tax.rs:31".into(), malformed: false };
        assert!(evaluate(&c, &direct, &ctx(&tools, &agents)).pass);

        let cx = ctx(&tools, &agents);
        assert!(match_arg("timeout_secs", &json!(">=300"), Some(&json!(600)), &cx).is_ok());
        assert!(match_arg("timeout_secs", &json!(">=300"), Some(&json!(60)), &cx).is_err());
        assert!(match_arg("timeout_secs", &json!(">=300"), None, &cx).is_err());
        assert!(match_arg("case_sensitive", &json!("!true"), None, &cx).is_ok());
        assert!(match_arg("case_sensitive", &json!("!true"), Some(&json!(false)), &cx).is_ok());
        assert!(match_arg("case_sensitive", &json!("!true"), Some(&json!(true)), &cx).is_err());
        assert!(match_arg("agent_name", &json!("@agent"), Some(&json!("ti_manager")), &cx).is_err());
        assert!(match_arg("agent_name", &json!("explorer"), Some(&json!("Explorer")), &cx).is_ok());
        // `semi_sr_dev` no existe en esta config: vale cualquier subagente válido
        assert!(match_arg("agent_name", &json!("semi_sr_dev"), Some(&json!("qa_tester")), &cx).is_ok());
    }

    #[test]
    fn powershell_rejects_bash_syntax() {
        let tools = tool_schema();
        let agents = vec![];
        let c = case(json!([{"tool":"shell_exec","args":{"command":"~out"},"os_shell":true}]));
        let bash = evaluate(&c, &obs("shell_exec", json!({"command":"mkdir -p build/out && ls build/out"})), &ctx(&tools, &agents));
        assert!(!bash.pass && bash.reason.contains("bash en PowerShell"));
        let ps = evaluate(&c, &obs("shell_exec", json!({"command":"New-Item -ItemType Directory -Force build/out"})), &ctx(&tools, &agents));
        assert!(ps.pass, "{}", ps.reason);
    }
}
