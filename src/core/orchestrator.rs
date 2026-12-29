use crate::config::HarnessConfig;
use crate::core::autonomy;
use crate::core::checkpoint::create_git_checkpoint;
use crate::core::client::{sanitize_tool_calls_for_storage, ChatMessage, LlamaClient, SlotOutcome};
use crate::core::events::{self, AgentEvent};
use crate::core::loop_guard::{extract_tolerant_tool_calls, malformed_tool_call_hint, MAX_MALFORMED_TOOL_RETRIES};
use crate::core::runtime::{estimate_tokens, AgentRunner, LlmParams};
use crate::core::sandbox;
use crate::core::source_gate::SourceGate;
use crate::core::subagent::{agent_verify_command, compact_history_keeping, cut_answer_note, run_subagent_with_sources, run_verify};
use crate::interfaces::tui_hud;
use crate::tools::{fsutil, get_tools_schema, is_edit_tool, page_check, runtime_os_shell_hint, with_companions};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MANAGER_SLOT_FILE: &str = "ti_manager_slot0.bin";
const SESSION_STATE_FILE: &str = ".harness/manager_session.json";
const SESSION_VERSION: u32 = 2;
const STAGNATION_WARN_TURNS: usize = 5;
const STAGNATION_HARD_STOP: usize = 10;
const MAX_LENGTH_CONTINUATIONS: usize = 2;
/// Encargos sin cambios, con el trabajo ya escrito, tras los que se pide contrastar con la petición y cerrar.
const REVIEWS_BEFORE_CLOSING: usize = 3;

/// Veces que se devuelve el trabajo por fallos comprobados antes de entregarlo con el aviso.
const MAX_FIX_ROUNDS: usize = 2;

/// Lo que el agente principal usa por su cuenta en modo directo, además de lo suyo.
const DIRECT_TOOLS: &[&str] = &[
    "list_files", "find_files", "search_code", "read_file", "write_file", "append_file", "apply_diff", "shell_exec", "bg_start",
    "bg_logs", "bg_kill", "serve_folder", "web_rag", "git_diff", "load_skill",
];

const DIRECT_PROMPT: &str = "Eres el agente principal de Opened-AI. Resuelve tú mismo la petición del usuario, de principio a fin, con tus herramientas.
- Lee lo que la petición cite antes de escribir sobre ello. Usa solo datos, comandos, cifras y enlaces que hayas visto ahí; lo que no conste, no lo pongas.
- Si la petición da por hecho algo que no existe en el proyecto (una función, un comando, un archivo), dilo al usuario: no lo documentes como real ni lo construyas por tu cuenta.
- Cumple todo lo que pide y nada que no pida. Decide tú el orden: no hacen falta planes ni documentos intermedios.
- Archivo largo: primera parte con `write_file` y el resto con `append_file`. Cambios puntuales: `apply_diff`.
- Prueba lo que hagas cuando se pueda ejecutar. Al terminar, el programa abre las páginas HTML que hayas escrito y te devuelve los fallos concretos que encuentre: no hace falta que montes esa revisión.
- `delegate_subagent` es opcional: solo para una parte grande e independiente, o que necesite otro rol (investigar a fondo en la web, recorrer un flujo en un navegador real, auditar seguridad). El subagente no ve esta conversación: dale rutas y datos exactos.
- Si una guía te sirve de verdad para esta tarea, ábrela con `load_skill`; si no, sigue sin ella.
- Acaba con un resumen breve: qué hiciste y dónde, qué comprobaste y qué quedó sin comprobar.";

/// Avisa una sola vez por proceso de que la caché KV del manager no funciona con este backend.
/// El turno sigue sin ella: solo se pierde la reutilización del prefijo tras cada delegación.
fn warn_slot_cache_once(why: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tui_hud::push_notice(
            0,
            true,
            &format!(
                "⚠️ Caché KV del manager no disponible ({}); se continúa sin ella. Si tu backend no soporta /slots, usa `server.enable_slot_caching: false`.",
                why
            ),
        );
    }
}

pub struct OrchestratorSummary {
    pub final_response: String,
    pub manager_prompt_tokens: usize,
    pub total_ephemeral_tokens_saved: usize,
    pub subagents_invoked: usize,
    /// `false` si se detuvo por divagación o por límite de iteraciones.
    pub completed: bool,
}

fn d_version() -> u32 {
    1
}

/// Estado conversacional persistente del TI Manager (`/resume`, ACP `session/load`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestratorSession {
    #[serde(default = "d_version")]
    pub version: u32,
    pub messages: Vec<ChatMessage>,
}

impl OrchestratorSession {
    pub fn new(config: &HarnessConfig, workspace: &Path) -> Self {
        Self {
            version: SESSION_VERSION,
            messages: vec![ChatMessage::system(build_manager_system_prompt(config, workspace))],
        }
    }

    pub fn session_path(workspace: &Path) -> PathBuf {
        workspace.join(SESSION_STATE_FILE)
    }

    /// Carga la sesión guardada. Si el JSON está corrupto se aparta como `.corrupt-<ts>`
    /// (antes se descartaba en silencio y se perdía).
    pub fn load_saved(workspace: &Path) -> Option<Self> {
        let path = Self::session_path(workspace);
        let raw = fs::read_to_string(&path).ok()?;
        match serde_json::from_str::<Self>(&raw) {
            Ok(s) if !s.messages.is_empty() => Some(s),
            Ok(_) => None,
            Err(e) => {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let bak = path.with_extension(format!("corrupt-{}", ts));
                let _ = fs::rename(&path, &bak);
                tui_hud::push_notice(
                    0,
                    true,
                    &format!("⚠️ Sesión corrupta ({}); respaldada en {}", e, bak.display()),
                );
                None
            }
        }
    }

    pub fn save(&self, workspace: &Path) {
        if let Ok(json_str) = serde_json::to_string_pretty(self) {
            let _ = fsutil::atomic_write(&Self::session_path(workspace), json_str.as_bytes());
        }
    }

    pub fn clear_saved(workspace: &Path) {
        let _ = fs::remove_file(Self::session_path(workspace));
    }
}

/// System prompt del TI Manager (formato original): prompt de la config + entorno OS +
/// regla anti-alucinación + workspace + memoria + roster completo (rol, modelo y tools).
pub fn build_manager_system_prompt(config: &HarnessConfig, workspace: &Path) -> String {
    let mgr_prompt = config
        .agents
        .get("ti_manager")
        .map(|a| a.system_prompt.trim())
        .unwrap_or("Eres el TI Manager de Opened-AI.");

    let memory_block = memory_note(workspace);
    let mut subagent_roster =
        String::from("\nSubagentes disponibles en config.yaml para `delegate_subagent`:\n");
    let mut roster_names: Vec<&String> = config.agents.keys().collect();
    roster_names.sort();
    for name in roster_names {
        if name != "ti_manager" {
            if let Some(a) = config.agents.get(name) {
                subagent_roster.push_str(&format!(
                    "- `{}` ({}) [Modelo: {} | Tools: {}]\n",
                    name,
                    a.role,
                    a.model,
                    a.allowed_tools.join(", ")
                ));
            }
        }
    }

    format!(
        "{}\n{}\nSi la petición da por hecho algo que no existe en el proyecto (una función, un comando, un archivo), dilo al usuario: no lo documentes como real ni lo construyas por tu cuenta.\nRegla anti-alucinación en `delegate_subagent`: NO afirmes de memoria nombres exactos de variantes, métodos o breaking changes de dependencias; delega el archivo, el error real observado y pide verificar la API instalada en disco cuando falte un símbolo. Para ejecutar builds, tests o solo reportar errores SIN editar archivos, delega SIEMPRE a `qa_tester` (nunca a `semi_sr_dev`). Delega subtareas atómicas: máximo 1 archivo objetivo (o ≤5 errores) por delegate_subagent.\nWorkspace base: {}\n{}{}",
        mgr_prompt,
        runtime_os_shell_hint(),
        workspace.display(),
        memory_block,
        subagent_roster
    )
}

/// Notas del proyecto para el agente principal.
fn memory_note(workspace: &Path) -> String {
    let memory_path = workspace.join(".harness").join("MEMORY.md");
    // Seguridad: la memoria del repo solo se inyecta si el usuario confió en el workspace
    if !sandbox::workspace_trusted() {
        String::new()
    } else {
        fs::read_to_string(&memory_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let truncated = memory_tail(&s, 1200);
            format!("\n[MEMORIA DEL PROYECTO (.harness/MEMORY.md)]:\n{}\n", truncated)
        })
        .unwrap_or_default()
    }
}

/// Prompt del modo directo: el mismo agente lee, escribe y prueba.
fn build_direct_system_prompt(config: &HarnessConfig, workspace: &Path) -> String {
    let mut roster: Vec<String> =
        config.agents.iter().filter(|(n, _)| *n != "ti_manager").map(|(n, a)| format!("- `{}`: {}", n, a.role)).collect();
    roster.sort();
    let guides: Vec<String> = crate::skills::discover_skills(workspace).into_iter().map(|s| s.name).collect();
    format!(
        "{}\n{}\nWorkspace base: {}\n{}\nSubagentes:\n{}\nGuías: {}\n",
        DIRECT_PROMPT,
        runtime_os_shell_hint(),
        workspace.display(),
        memory_note(workspace),
        roster.join("\n"),
        guides.join(", ")
    )
}

/// Herramientas del modo directo. Solo las que la configuración ya da a algún agente: si alguien quitó
/// la consola a todos, este modo no se la devuelve.
fn direct_tools(config: &HarnessConfig, own: &[String]) -> Vec<String> {
    let granted = |t: &str| config.agents.values().any(|a| a.allowed_tools.iter().any(|x| x == t));
    let mut out = own.to_vec();
    for t in DIRECT_TOOLS.iter().filter(|t| granted(t)) {
        if !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    with_companions(out)
}

#[derive(Default)]
struct Findings {
    broken: Vec<String>,
    doubtful: Vec<String>,
    checked: Vec<String>,
    skipped: Vec<String>,
}

impl Findings {
    fn for_model(&self, direct: bool) -> String {
        let mut t = String::from("[COMPROBACIÓN AUTOMÁTICA]: el programa probó el resultado y encontró esto:\n");
        for b in &self.broken {
            t.push_str(&format!("- FALLO: {}\n", b));
        }
        for d in &self.doubtful {
            t.push_str(&format!("- POR REVISAR (déjalo si es intencionado): {}\n", d));
        }
        t.push_str(if direct {
            "Busca la causa, corrígela con cambios puntuales y responde con el resumen final. Se volverá a comprobar."
        } else {
            "Delega SOLO la corrección de esos puntos, citándolos tal cual, a un agente que edite, y luego entrega el informe final. Se volverá a comprobar."
        });
        t
    }

    fn for_user(&self) -> String {
        let mut t = String::new();
        for (title, items) in [
            ("⚠️ Sigue fallando según la comprobación automática", &self.broken),
            ("Por revisar", &self.doubtful),
            ("Comprobado por el programa", &self.checked),
            ("Sin comprobar", &self.skipped),
        ] {
            if !items.is_empty() {
                t.push_str(&format!("\n\n{}:\n- {}", title, items.join("\n- ")));
            }
        }
        t
    }
}

/// Lo que el programa puede comprobar sin gastar tokens: el comando de verificación y las páginas escritas.
async fn closing_checks(config: &HarnessConfig, workspace: &Path, sources: &SourceGate, verify: Option<&str>) -> Findings {
    let mut f = Findings::default();
    if let Some(cmd) = verify {
        tui_hud::push_action(0, "Verify", cmd, "comprobación final");
        match run_verify(workspace, config, cmd).await {
            (true, _) => f.checked.push(format!("`{}` pasa", cmd)),
            (false, out) => f.broken.push(format!("`{}` falla:\n{}", cmd, out)),
        }
    }
    let pages = sources.pages();
    if !pages.is_empty() {
        tui_hud::set_activity("🔎 Comprobando las páginas en el navegador".to_string());
        let p = page_check::check_pages(config, workspace, &pages).await;
        f.broken.extend(p.broken);
        f.doubtful = p.doubtful;
        f.checked.extend(p.checked);
        f.skipped = p.skipped;
    }
    f
}

/// Tools del manager con los subagentes que existen de verdad en esta configuración.
fn manager_tools(config: &HarnessConfig, allowed: &[String]) -> Vec<serde_json::Value> {
    let mut names: Vec<&str> = config.agents.keys().map(|k| k.as_str()).filter(|k| *k != "ti_manager").collect();
    names.sort();
    let mut tools = get_tools_schema(allowed);
    for t in tools.iter_mut().filter(|t| t["function"]["name"] == "delegate_subagent") {
        t["function"]["parameters"]["properties"]["agent_name"] =
            serde_json::json!({ "type": "string", "enum": names, "description": "Subagente que hará la tarea" });
    }
    tools
}

/// Final de la memoria, por líneas completas: las notas nuevas se añaden abajo.
fn memory_tail(text: &str, max_chars: usize) -> String {
    let skip = text.chars().count().saturating_sub(max_chars);
    if skip == 0 {
        return text.to_string();
    }
    let tail: String = text.chars().skip(skip).collect();
    let body = tail.split_once('\n').map_or(tail.as_str(), |(_, rest)| rest);
    format!("[… notas anteriores omitidas; `project_memory` las muestra …]\n{}", body)
}

/// `(hechos, pendientes)` de `.harness/PLAN.md`.
pub fn plan_counts(workspace: &Path) -> (usize, usize) {
    let Ok(content) = fs::read_to_string(workspace.join(".harness").join("PLAN.md")) else {
        return (0, 0);
    };
    let (mut done, mut pending) = (0, 0);
    for line in content.lines() {
        let t = line.trim();
        let lower = t.to_lowercase();
        if lower.starts_with("- [x]") || t.contains('✅') {
            done += 1;
        } else if lower.starts_with("- [ ]") || t.contains('⬜') {
            pending += 1;
        }
    }
    (done, pending)
}

/// Entradas del plan para clientes ACP (`session/update` → `plan`).
pub fn plan_entries(workspace: &Path) -> Vec<(String, bool)> {
    let Ok(content) = fs::read_to_string(workspace.join(".harness").join("PLAN.md")) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|line| {
            let t = line.trim();
            let lower = t.to_lowercase();
            if lower.starts_with("- [x]") {
                Some((t[5..].trim().to_string(), true))
            } else if lower.starts_with("- [ ]") {
                Some((t[5..].trim().to_string(), false))
            } else {
                None
            }
        })
        .collect()
}

pub fn format_plan_progress_bar(workspace: &Path) -> Option<String> {
    let (done, pending) = plan_counts(workspace);
    let total = done + pending;
    if total == 0 {
        return None;
    }
    let pct = (done * 100) / total;
    let filled = (done * 16) / total;
    Some(format!(
        "📊 [PLAN.md: [{}{}] {}% ({}/{} hitos)]",
        "█".repeat(filled),
        "░".repeat(16usize.saturating_sub(filled)),
        pct,
        done,
        total
    ))
}

/// Modo de un solo tiro (`oai run`, MCP, proxy): crea sesión nueva.
pub async fn run_orchestrator(
    client: &LlamaClient,
    config: &HarnessConfig,
    workspace: &Path,
    user_goal: &str,
) -> Result<OrchestratorSummary> {
    let mut session = OrchestratorSession::new(config, workspace);
    run_orchestrator_with_session(&mut session, client, config, workspace, user_goal).await
}

/// Bucle principal del TI Manager reutilizando `session.messages`.
/// Si `max_iterations == 0` no hay límite fijo; lo protegen la compactación, el presupuesto
/// de contexto del runtime y el control anti-divagación.
pub async fn run_orchestrator_with_session(
    session: &mut OrchestratorSession,
    client: &LlamaClient,
    config: &HarnessConfig,
    workspace: &Path,
    user_goal: &str,
) -> Result<OrchestratorSummary> {
    let mgr_cfg = config
        .agents
        .get("ti_manager")
        .context("El agente 'ti_manager' debe existir en la config")?;

    if session.messages.is_empty() {
        *session = OrchestratorSession::new(config, workspace);
    }
    let sources = SourceGate::from_request(workspace, user_goal).with_minutes(config.context_budget.max_minutes);
    let mut goal_msg = crate::core::agent_spec::manager_user_message(workspace, user_goal);
    for note in [sources.renamed_note(), sources.missing_note()].into_iter().flatten() {
        goal_msg.push_str(&format!("\n\n{}", note));
    }
    session.messages.push(ChatMessage::user(goal_msg));

    let mut runner = AgentRunner::new(client, config, workspace, "ti_manager", mgr_cfg.allowed_tools.clone(), 0);
    runner.sources = Some(&sources);
    let context = runner.effective_context(&mgr_cfg.model).await;
    let direct = autonomy::is_direct(client, config, &mgr_cfg.model, context).await;
    runner.direct = direct;
    let allowed = if direct { direct_tools(config, &mgr_cfg.allowed_tools) } else { mgr_cfg.allowed_tools.clone() };
    runner.allowed = allowed.clone();
    // El mismo historial puede venir de otro modelo o de otro modo
    session.messages[0] =
        ChatMessage::system(if direct { build_direct_system_prompt(config, workspace) } else { build_manager_system_prompt(config, workspace) });
    let params = LlmParams {
        model: &mgr_cfg.model,
        tools: Some(manager_tools(config, &allowed)),
        temperature: mgr_cfg.temperature,
        max_tokens: mgr_cfg.max_tokens,
        extra_body: mgr_cfg.effective_extra_body(),
    };

    let mut total_ephemeral_tokens_saved = 0usize;
    let mut subagents_invoked = 0usize;
    let mut manager_prompt_tokens = 0usize;
    let mut turns_since_progress = 0usize;
    let mut consecutive_subagent_stalls = 0usize;
    let mut continuations = 0usize;
    let mut malformed_retries = 0usize;
    let mut partial_answer = String::new();
    let mut work_written = false;
    let mut reviews = 0usize;
    let mut closing = false;
    let mut edits_made = 0usize;
    let mut fix_rounds = 0usize;
    let mut checkpointed = false;

    let unlimited = mgr_cfg.max_iterations == 0;
    let max_label = if unlimited { "∞".to_string() } else { mgr_cfg.max_iterations.to_string() };
    let t_mgr = Instant::now();
    let mut speed_samples: Vec<f64> = Vec::new();

    tui_hud::sync_plan(workspace);
    tui_hud::set_mode_orchestrator(&mgr_cfg.model, mgr_cfg.max_iterations);
    tui_hud::push_group_header("👔", "TI MANAGER", &format!("{} · {} · turnos {}", mgr_cfg.model, if direct { "modo directo" } else { "modo guiado" }, max_label));

    let avg = |v: &[f64]| if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };

    let mut step = 0usize;
    loop {
        step += 1;
        if !unlimited && step > mgr_cfg.max_iterations {
            break;
        }
        if sources.time_is_up() && !closing {
            closing = true;
            tui_hud::push_notice(0, true, "⏱️ Tiempo casi agotado: el TI Manager cierra con un informe.");
            session.messages.push(ChatMessage::user(format!(
                "[TIEMPO AGOTADO]: no uses más herramientas ni delegues. Entrega AHORA el informe final (<250 palabras): qué quedó hecho y dónde, qué se comprobó de verdad, y qué falta o falla respecto a la petición: «{}»",
                sources.request_excerpt()
            )));
        }
        let turn_tag = if unlimited { format!("{}", step) } else { format!("{}/{}", step, mgr_cfg.max_iterations) };
        tui_hud::set_activity(format!("👔 Pensando • Turno {}", turn_tag));

        let resp = runner.call_llm(&mut session.messages, &params).await?;
        manager_prompt_tokens = resp.prompt_tokens + resp.completion_tokens;
        if resp.tokens_per_sec > 0.0 {
            speed_samples.push(resp.tokens_per_sec);
        }
        tui_hud::set_kv_and_speed(manager_prompt_tokens, resp.tokens_per_sec);
        if !resp.reasoning.trim().is_empty() {
            tui_hud::push_thinking(0, &format!("TI Manager t{}", step), &resp.reasoning);
        }

        let tool_calls = if closing {
            Vec::new()
        } else {
            extract_tolerant_tool_calls(&resp.content, &resp.tool_calls, &allowed)
        };

        if tool_calls.is_empty() {
            if resp.finish_reason == "length" && continuations < MAX_LENGTH_CONTINUATIONS {
                continuations += 1;
                partial_answer.push_str(&resp.content);
                session.messages.push(ChatMessage::assistant_turn(&resp, None));
                session.messages.push(ChatMessage::user(cut_answer_note(&resp.content)));
                continue;
            }
            if !closing && malformed_retries < MAX_MALFORMED_TOOL_RETRIES {
                if let Some(hint) = malformed_tool_call_hint(&resp.content, &allowed) {
                    malformed_retries += 1;
                    tui_hud::push_notice(
                        0,
                        true,
                        &format!("⚠️ TI Manager: tool call mal formada; pidiendo reintento ({}/{}).", malformed_retries, MAX_MALFORMED_TOOL_RETRIES),
                    );
                    session.messages.push(ChatMessage::assistant_turn(&resp, None));
                    session.messages.push(ChatMessage::user(hint));
                    continue;
                }
            }
            let mut final_text = format!("{}{}", partial_answer, resp.content);
            // El programa comprueba el resultado; el modelo solo vuelve a intervenir si algo falla
            if !closing {
                let verify = if direct && edits_made > 0 { agent_verify_command(config, &mgr_cfg.verify_command) } else { None };
                let found = closing_checks(config, workspace, &sources, verify.as_deref()).await;
                let fixable = !found.broken.is_empty() || (fix_rounds == 0 && !found.doubtful.is_empty());
                if fixable && fix_rounds < MAX_FIX_ROUNDS {
                    fix_rounds += 1;
                    partial_answer.clear();
                    tui_hud::push_notice(0, true, &format!("🔎 Comprobación automática: {} fallos por corregir.", found.broken.len() + found.doubtful.len()));
                    session.messages.push(ChatMessage::assistant_turn(&resp, None));
                    session.messages.push(ChatMessage::user(found.for_model(direct)));
                    continue;
                }
                final_text = format!("{}{}", final_text.trim(), found.for_user());
            }
            if closing {
                if final_text.trim().is_empty() || !resp.tool_calls.is_empty() {
                    final_text.push_str(&format!(
                        "\n{}\nRevisa `.harness/PLAN.md` para ver lo pendiente.",
                        format_plan_progress_bar(workspace).unwrap_or_default()
                    ));
                }
                final_text = format!("⏱️ Se agotó el tiempo ({} min); puede quedar trabajo pendiente.\n{}", config.context_budget.max_minutes, final_text.trim());
            }
            session.messages.push(ChatMessage::assistant_turn(&resp, None));
            session.save(workspace);

            tui_hud::sync_plan(workspace);
            tui_hud::set_activity("Esperando instrucción");
            tui_hud::push_group_footer(
                0,
                if closing { "!" } else { "✅" },
                &format!(
                    "{} · {} turnos · {:.1}s · {:.1} t/s · {} subagentes · +{} tk ahorrados",
                    if closing { "Cerrado por tiempo" } else { "Completado" },
                    step,
                    t_mgr.elapsed().as_secs_f64(),
                    avg(&speed_samples),
                    subagents_invoked,
                    total_ephemeral_tokens_saved
                ),
            );
            events::emit(AgentEvent::Final { agent: "ti_manager".into(), text: final_text.clone() });
            return Ok(OrchestratorSummary {
                final_response: final_text,
                manager_prompt_tokens,
                total_ephemeral_tokens_saved,
                subagents_invoked,
                completed: !closing,
            });
        }

        session.messages.push(ChatMessage::assistant_turn(&resp, Some(sanitize_tool_calls_for_storage(&tool_calls))));
        // Guardar ya: si el proceso muere a mitad, `repair_tool_pairs` completa los resultados
        session.save(workspace);

        let mut made_concrete_progress = false;
        let mut pending_escalation: Option<ChatMessage> = None;
        let mut review_due = false;

        for tc in &tool_calls {
            let tool_name = tc.function.name.as_str();

            if tool_name == "delegate_subagent" && allowed.iter().any(|t| t == "delegate_subagent") {
                let args: serde_json::Value = match crate::core::client::parse_valid_tool_args(&tc.function.arguments) {
                    Ok(v) => v,
                    Err(msg) => {
                        session.messages.push(ChatMessage::tool_result(&tc.id, tool_name, msg));
                        continue;
                    }
                };
                if let Err(msg) = runner.loop_guard.check_call(tool_name, &tc.function.arguments) {
                    session.messages.push(ChatMessage::tool_result(&tc.id, tool_name, msg));
                    continue;
                }
                let target_agent = args["agent_name"]
                    .as_str()
                    .or_else(|| args["subagent"].as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let task_brief = ["task_brief", "task", "prompt", "instructions", "description"]
                    .iter()
                    .find_map(|k| args[*k].as_str())
                    .unwrap_or("")
                    .to_string();
                if target_agent.is_empty() || task_brief.trim().is_empty() {
                    session.messages.push(ChatMessage::tool_result(
                        &tc.id,
                        tool_name,
                        "[ERROR delegate_subagent]: falta `agent_name` o `task_brief` no vacío. Indica en <150 palabras el archivo objetivo y los cambios exactos.",
                    ));
                    continue;
                }
                let context_hints = args["context_hints"].as_str().map(|s| s.to_string());

                tui_hud::set_activity(format!("💾 Guardando slot KV ({})…", mgr_cfg.model));
                // Si no se guardó (modelo no listo, caché desactivada) no se restaura: un .bin viejo
                // de una delegación anterior corrompería el contexto del manager.
                let slot = client.save_slot(&mgr_cfg.model, 0, MANAGER_SLOT_FILE).await;
                if let SlotOutcome::Failed(why) = &slot {
                    warn_slot_cache_once(why);
                }
                let slot_saved = slot.is_done();
                tui_hud::set_activity(format!("🤖 Delegando → @{}", target_agent));
                events::emit(AgentEvent::ToolStart {
                    id: tc.id.clone(),
                    agent: "ti_manager".into(),
                    tool: tool_name.into(),
                    title: format!("@{}: {}", target_agent, task_brief.chars().take(80).collect::<String>()),
                    kind: "think",
                    path: None,
                });
                let t_del = Instant::now();

                let outcome = run_subagent_with_sources(
                    client,
                    config,
                    workspace,
                    &target_agent,
                    &task_brief,
                    context_hints.as_deref(),
                    &sources,
                )
                .await;

                if slot_saved {
                    tui_hud::set_activity(format!("♻️ Restaurando slot KV ({})…", mgr_cfg.model));
                    if let SlotOutcome::Failed(why) = client.restore_slot(&mgr_cfg.model, 0, MANAGER_SLOT_FILE).await {
                        warn_slot_cache_once(&why);
                    }
                }
                tui_hud::sync_plan(workspace);

                let (result_text, stalled, preview, ok) = match outcome {
                    Ok(report) => {
                        subagents_invoked += 1;
                        total_ephemeral_tokens_saved += report.ephemeral_tokens_discarded;
                        tui_hud::add_saved_kv(report.ephemeral_tokens_discarded, 1);
                        let progress = report.is_progress();
                        if progress {
                            made_concrete_progress = true;
                        }
                        // Un cambio de archivos invalida lecturas previas del manager; sin cambios,
                        // repetir el mismo encargo es un bucle
                        if report.files_changed {
                            runner.loop_guard.note_mutation();
                            work_written = true;
                        } else if work_written {
                            reviews += 1;
                            review_due = reviews % REVIEWS_BEFORE_CLOSING == 0;
                        }
                        let preview: String = report.summary_deliverable.chars().take(260).collect();
                        (report.to_compact_prompt_block(), !progress, preview, progress)
                    }
                    Err(e) => {
                        let err = format!("[ERROR ejecutando subagente '{}']: {}", target_agent, e);
                        (err.clone(), true, err, false)
                    }
                };
                events::emit(AgentEvent::ToolEnd {
                    id: tc.id.clone(),
                    agent: "ti_manager".into(),
                    tool: tool_name.into(),
                    ok,
                    ms: t_del.elapsed().as_millis(),
                    preview: result_text.chars().take(600).collect(),
                });
                session.messages.push(ChatMessage::tool_result(&tc.id, tool_name, result_text));

                if stalled {
                    consecutive_subagent_stalls += 1;
                    if consecutive_subagent_stalls >= 2 {
                        let question = format!(
                            "@{} falló o agotó iteraciones {} veces seguidas. Último bloque:\n{}\n\n¿Cómo deseas proceder?",
                            target_agent, consecutive_subagent_stalls, preview
                        );
                        let options = vec![
                            "Dar pista exacta o firma de API para desbloquear".to_string(),
                            "Saltar este submódulo y continuar con el siguiente de PLAN.md".to_string(),
                            "Revertir cambios recientes en este módulo".to_string(),
                            "Pausar aquí y revisar manualmente".to_string(),
                        ];
                        tui_hud::push_notice(
                            0,
                            true,
                            &format!(
                                "🙋 Escalando al usuario tras {} fallos consecutivos de subagente.",
                                consecutive_subagent_stalls
                            ),
                        );
                        let user_choice = tui_hud::request_clarification(&question, &options).await;
                        // Se añade tras el resto de resultados del turno, que deben ir seguidos
                        pending_escalation = Some(ChatMessage::user(format!(
                            "{} TRAS {} FALLOS CONSECUTIVOS DE SUBAGENTE]: {}",
                            crate::core::subagent::ESCALATION_PREFIX, consecutive_subagent_stalls, user_choice
                        )));
                        consecutive_subagent_stalls = 0;
                    }
                } else {
                    consecutive_subagent_stalls = 0;
                }
                session.save(workspace);
                continue;
            }

            let plan_before = plan_counts(workspace);
            if direct && !checkpointed && config.context_budget.auto_git_checkpoint && (is_edit_tool(tool_name) || matches!(tool_name, "shell_exec" | "bg_start")) {
                checkpointed = true;
                create_git_checkpoint(workspace, "pre-ti_manager").await;
            }
            let out = runner.run_tool(tc, &format!("turno {}", turn_tag)).await;
            if out.ok && is_edit_tool(tool_name) {
                edits_made += 1;
            }
            // Trabajando por su cuenta, leer o probar también es avanzar (las repeticiones las corta el loop guard)
            made_concrete_progress |= direct && out.ok;
            match tool_name {
                "update_plan" if out.ok => {
                    let after = plan_counts(workspace);
                    // Solo cuenta como avance si se marcó un hito nuevo o se creó el plan
                    if after.0 > plan_before.0 || (plan_before.0 + plan_before.1 == 0 && after.0 + after.1 > 0) {
                        made_concrete_progress = true;
                    }
                    tui_hud::sync_plan(workspace);
                    events::emit(AgentEvent::Plan { entries: plan_entries(workspace) });
                }
                // Sin humano (MCP/ACP/serve) `clarify` recibe una respuesta automática: no es avance.
                "clarify" if out.ok && !out.text.starts_with("[MODO NO INTERACTIVO") => made_concrete_progress = true,
                "git_checkpoint" | "git_rollback" if out.ok => made_concrete_progress = true,
                _ => {}
            }
            session.messages.push(ChatMessage::tool_result(&tc.id, tool_name, out.text));
        }

        session.messages.extend(pending_escalation);
        if review_due {
            tui_hud::push_notice(0, false, &format!("🎯 {} revisiones: contrastando con la petición original.", reviews));
            session.messages.push(ChatMessage::user(format!(
                "[CONTROL DE CIERRE]: van {} revisiones desde que hay trabajo escrito. Vuelve a la petición original: «{}». Si falta algún requisito suyo o hay un fallo comprobado, delega SOLO ese arreglo. Si quedan hitos sin empezar, sigue con ellos. Si no, no pidas más revisiones ni mejoras no solicitadas: entrega el informe final, diciendo qué se comprobó y qué no.",
                reviews,
                sources.request_excerpt()
            )));
        }

        if made_concrete_progress {
            turns_since_progress = 0;
        } else {
            turns_since_progress += 1;
            if turns_since_progress >= STAGNATION_HARD_STOP {
                let bar_note = format_plan_progress_bar(workspace).unwrap_or_default();
                session.save(workspace);
                tui_hud::set_activity("Pausa anti-divagación");
                tui_hud::push_group_footer(
                    0,
                    "!",
                    &format!("Pausa anti-divagación · {} turnos · {:.1}s", step, t_mgr.elapsed().as_secs_f64()),
                );
                let text = format!(
                    "⏸️ Control anti-divagación activado tras {} turnos sin registrar un nuevo hito concreto.\n{}\nRevisa `.harness/PLAN.md` y envía una instrucción puntual para continuar desde este checkpoint.",
                    turns_since_progress, bar_note
                );
                events::emit(AgentEvent::Final { agent: "ti_manager".into(), text: text.clone() });
                return Ok(OrchestratorSummary {
                    final_response: text,
                    manager_prompt_tokens,
                    total_ephemeral_tokens_saved,
                    subagents_invoked,
                    completed: false,
                });
            } else if turns_since_progress % STAGNATION_WARN_TURNS == 0 {
                tui_hud::push_notice(
                    0,
                    true,
                    &format!(
                        "[pausa] Checkpoint Anti-Divagación ({} turnos sin avance concreto). Solicitando hito o síntesis...",
                        turns_since_progress
                    ),
                );
                session.messages.push(ChatMessage::user(format!(
                    "[CONTROL DE AVANCE / ANTI-DIVAGACIÓN]: Llevas {} turnos consecutivos sin completar un subagente ni actualizar `.harness/PLAN.md`. NO sigas leyendo archivos repetidamente ni divagando: (1) actualiza `.harness/PLAN.md` con checkboxes `- [x]` / `- [ ]`, (2) delega una subtarea pequeña y concreta, o (3) entrega al usuario el reporte final con lo completado y lo pendiente.",
                    turns_since_progress
                )));
            }
        }
        session.save(workspace);

        if direct {
            if let Some(what) = runner.relieve_direct(&mut session.messages, &params, resp.prompt_tokens + resp.completion_tokens).await {
                tui_hud::push_notice(0, false, &format!("· TI Manager: {}", what));
                session.save(workspace);
            }
            continue;
        }
        // Compactación por umbral del manager (además del presupuesto duro del runtime)
        let compact_enabled = mgr_cfg.auto_compact_context.unwrap_or(true);
        let threshold = match mgr_cfg.compact_threshold_tokens {
            Some(t) => t,
            // Sin umbral explícito: soft limit, acotado al 75% del contexto efectivo real
            None => config
                .context_budget
                .soft_limit_tokens
                .min(runner.effective_context(&mgr_cfg.model).await * 3 / 4),
        };
        let current = resp.prompt_tokens.max(estimate_tokens(&session.messages));
        if compact_enabled && current >= threshold && session.messages.len() >= 6 {
            let before_len = session.messages.len();
            compact_history_keeping(&mut session.messages, threshold / 4);
            tui_hud::push_notice(
                0,
                false,
                &format!("· Auto-compactación TI Manager ({} tk): {} → {} mensajes", current, before_len, session.messages.len()),
            );
            session.save(workspace);
        }
    }

    session.save(workspace);
    let text = "Se alcanzó el número máximo de iteraciones del TI Manager.".to_string();
    events::emit(AgentEvent::Final { agent: "ti_manager".into(), text: text.clone() });
    Ok(OrchestratorSummary {
        final_response: text,
        manager_prompt_tokens,
        total_ephemeral_tokens_saved,
        subagents_invoked,
        completed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_sees_the_newest_memory_notes() {
        let notes: Vec<String> = (0..200).map(|i| format!("- nota {}", i)).collect();
        let t = memory_tail(&notes.join("\n"), 1200);
        assert!(t.ends_with("- nota 199") && !t.contains("- nota 0\n") && t.chars().count() < 1300);
        assert_eq!(memory_tail("corta", 1200), "corta");
    }

    #[test]
    fn manager_prompt_keeps_original_full_roster() {
        let cfg: HarnessConfig = serde_yaml::from_str(
            "agents:\n  ti_manager:\n    model: m\n    system_prompt: \"Eres el manager.\"\n    allowed_tools: [delegate_subagent]\n  explorer:\n    model: qwen-x\n    role: Explorador\n    allowed_tools: [read_file, search_code]\n",
        )
        .unwrap();
        let p = build_manager_system_prompt(&cfg, Path::new("/tmp/ws"));
        assert!(p.starts_with("Eres el manager."));
        assert!(p.contains("- `explorer` (Explorador) [Modelo: qwen-x | Tools: read_file, search_code]"));
        assert!(p.contains("Regla anti-alucinación"));
        assert!(p.contains(crate::tools::runtime_os_shell_hint()));
    }

    #[test]
    fn corrupt_session_is_backed_up_not_lost() {
        let ws = std::env::temp_dir().join(format!("oai_sess_{}", std::process::id()));
        fs::create_dir_all(ws.join(".harness")).unwrap();
        fs::write(OrchestratorSession::session_path(&ws), "{ roto").unwrap();
        assert!(OrchestratorSession::load_saved(&ws).is_none());
        let backups: Vec<_> = fs::read_dir(ws.join(".harness"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("corrupt"))
            .collect();
        assert_eq!(backups.len(), 1);
        let _ = fs::remove_dir_all(&ws);
    }
}
