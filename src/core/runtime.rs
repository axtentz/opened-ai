//! Runtime compartido por todos los bucles agénticos (TI Manager, subagentes y modo directo):
//! - presupuesto de contexto **antes** de cada llamada (compacta en vez de dejar que el servidor falle),
//! - recuperación ante `ContextOverflow`,
//! - despacho de herramientas con validación de argumentos, loop guard, HUD y eventos.

use crate::core::autonomy;
use crate::config::HarnessConfig;
use crate::core::client::{drop_past_reasoning, parse_valid_tool_args, ChatMessage, ChatRequest, ContextOverflow, LlamaClient, LlmResponse, ToolCall};
use crate::core::events::{self, AgentEvent};
use crate::core::loop_guard::{repair_json, LoopGuard};
use crate::core::source_gate::SourceGate;
use crate::core::subagent::{compact_ephemeral_history, compact_history_keeping, slim_written_files};
use crate::interfaces::tui_hud;
use crate::tools::mcp_client::McpSession;
use crate::tools::{execute_tool, is_edit_tool, ToolCtx, ToolOutput};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

/// Estimación barata de tokens (~3.2 chars/token para código y español mezclados + overhead por mensaje).
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    let chars: usize = messages
        .iter()
        .map(|m| {
            m.content.as_ref().map(|c| c.len()).unwrap_or(0)
                + m.reasoning_content.as_ref().map(|c| c.len()).unwrap_or(0)
                + m.tool_calls
                    .as_ref()
                    .map(|tcs| tcs.iter().map(|t| t.function.arguments.len() + t.function.name.len() + 16).sum())
                    .unwrap_or(0)
        })
        .sum();
    chars * 10 / 32 + messages.len() * 8
}

/// Estimación de tokens de los schemas de tools enviados en cada llamada.
pub fn estimate_schema_tokens(tools: &Option<Vec<Value>>) -> usize {
    tools
        .as_ref()
        .and_then(|t| serde_json::to_string(t).ok())
        .map(|s| s.len() * 10 / 32)
        .unwrap_or(0)
}

/// Recorta salidas de herramientas antiguas (conserva las `keep_last` más recientes intactas).
pub fn shrink_tool_outputs(messages: &mut [ChatMessage], keep_last: usize, max_chars: usize) -> bool {
    let tool_idx: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "tool")
        .map(|(i, _)| i)
        .collect();
    let mut changed = false;
    let cut = tool_idx.len().saturating_sub(keep_last);
    for &i in &tool_idx[..cut] {
        if let Some(c) = messages[i].content.as_mut() {
            if c.chars().count() > max_chars {
                let head: String = c.chars().take(max_chars).collect();
                *c = format!("{}… [salida antigua recortada]", head);
                changed = true;
            }
        }
    }
    changed
}

/// Descarta el razonamiento de los pasos antiguos (conserva los `keep_last` más recientes).
fn drop_old_reasoning(messages: &mut [ChatMessage], keep_last: usize) -> bool {
    let mut changed = false;
    for m in messages.iter_mut().rev().filter(|m| m.reasoning_content.is_some()).skip(keep_last) {
        m.reasoning_content = None;
        changed = true;
    }
    changed
}

pub struct AgentRunner<'a> {
    pub client: &'a LlamaClient,
    pub config: &'a HarnessConfig,
    pub workspace: &'a Path,
    pub agent: String,
    pub depth: usize,
    pub allowed: Vec<String>,
    pub loop_guard: LoopGuard,
    /// Ya se le dijo que copie en vez de reescribir: se dice una vez.
    told_to_copy: bool,
    /// Fuentes que el encargo obliga a leer antes de escribir.
    pub sources: Option<&'a SourceGate>,
    /// Modelo capaz: trabaja por su cuenta, sin los frenos pensados para modelos pequeños.
    pub direct: bool,
    /// Archivos cuyo contenido conoce este agente, y veces que se le frenó sobrescribir uno ajeno.
    pub known_files: HashSet<PathBuf>,
    /// Herramientas de servidores MCP abiertos para este agente (se cierran con él).
    pub mcp: McpSession,
    blind_blocks: HashMap<PathBuf, usize>,
    /// Archivos grandes que ya se avisó de que iban a quedar en mucho menos.
    shrink_told: HashSet<PathBuf>,
}

const MAX_BLIND_BLOCKS: usize = 2;

pub struct LlmParams<'a> {
    pub model: &'a str,
    pub tools: Option<Vec<Value>>,
    pub temperature: f32,
    pub max_tokens: usize,
    pub extra_body: Option<Value>,
}

impl<'a> AgentRunner<'a> {
    pub fn new(
        client: &'a LlamaClient,
        config: &'a HarnessConfig,
        workspace: &'a Path,
        agent: &str,
        allowed: Vec<String>,
        depth: usize,
    ) -> Self {
        Self {
            client,
            config,
            workspace,
            agent: agent.to_string(),
            depth,
            allowed,
            loop_guard: LoopGuard::new(2),
            told_to_copy: false,
            sources: None,
            direct: false,
            known_files: HashSet::new(),
            blind_blocks: HashMap::new(),
            shrink_told: HashSet::new(),
            mcp: McpSession::default(),
        }
    }

    /// Contexto efectivo: min(límite del agente o global, `n_ctx` real del servidor).
    pub async fn effective_context(&self, model: &str) -> usize {
        let global = self.config.context_budget.max_context_tokens;
        let cfg_max = self
            .config
            .agents
            .get(&self.agent)
            .map(|a| a.context_limit(global))
            .unwrap_or(global);
        let real = self.client.cached_context_size(model).await.unwrap_or(cfg_max);
        cfg_max.min(real)
    }

    /// Límite efectivo de prompt: contexto efectivo − respuesta − schemas de tools − margen.
    /// Los schemas viajan en cada llamada: con ventanas de 8-16K pueden ser una parte grande.
    async fn prompt_budget(&self, model: &str, max_tokens: usize, tools: &Option<Vec<Value>>) -> usize {
        self.effective_context(model)
            .await
            .saturating_sub(max_tokens + 512 + estimate_schema_tokens(tools))
            .max(1024)
    }

    fn fit_to_budget(messages: &mut Vec<ChatMessage>, budget: usize) -> bool {
        let mut changed = false;
        // Lo primero que se sacrifica es el razonamiento viejo: los resultados de las herramientas
        // son hechos. Así un modelo que piensa cabe también en ventanas de 8-16K.
        for keep in [2, 1] {
            if estimate_tokens(messages) > budget {
                changed |= drop_old_reasoning(messages, keep);
            }
        }
        if estimate_tokens(messages) > budget {
            changed |= slim_written_files(messages);
        }
        if estimate_tokens(messages) > budget {
            changed |= shrink_tool_outputs(messages, 2, 1200);
        }
        if estimate_tokens(messages) > budget && messages.len() >= 6 {
            compact_history_keeping(messages, budget / 4);
            changed = true;
        }
        if estimate_tokens(messages) > budget {
            changed |= shrink_tool_outputs(messages, 0, 400);
        }
        if estimate_tokens(messages) > budget {
            changed |= drop_old_reasoning(messages, 0);
        }
        changed
    }

    /// Alivio del contexto de un modelo que trabaja por su cuenta: primero suelta lo que ya está en
    /// disco y solo resume el resto si no basta. Resumir de más obliga a releer las fuentes.
    pub async fn relieve_direct(&mut self, messages: &mut Vec<ChatMessage>, p: &LlmParams<'_>, used: usize) -> Option<&'static str> {
        let limit = self.prompt_budget(p.model, p.max_tokens, &p.tools).await * 9 / 10;
        let before = estimate_tokens(messages);
        if used.max(before) < limit {
            return None;
        }
        drop_old_reasoning(messages, 2);
        slim_written_files(messages);
        if estimate_tokens(messages) * 10 < limit * 7 {
            return Some("archivos ya escritos retirados del contexto");
        }
        compact_history_keeping(messages, limit / 4);
        self.loop_guard.note_compaction();
        Some("historial resumido")
    }

    /// Llama al LLM con control de presupuesto y un reintento tras compactar si el servidor
    /// reporta desborde de contexto.
    pub async fn call_llm(&mut self, messages: &mut Vec<ChatMessage>, p: &LlmParams<'_>) -> Result<LlmResponse> {
        let strip = self.config.context_budget.strip_historical_thinking;
        if !self.config.context_budget.return_reasoning {
            drop_old_reasoning(messages, 0);
        } else if strip {
            drop_past_reasoning(messages);
        }
        let budget = self.prompt_budget(p.model, p.max_tokens, &p.tools).await;
        if Self::fit_to_budget(messages, budget) {
            self.loop_guard.note_compaction();
            tui_hud::push_notice(
                self.depth,
                false,
                &format!("· Contexto de @{} ajustado al presupuesto (~{} tk)", self.agent, budget),
            );
        }
        // Se reserva poco y se permite lo que quede libre: casi todas las respuestas son cortas, pero
        // razonar y escribir un archivo comparten la misma
        let context = self.effective_context(p.model).await;
        let free = budget.saturating_sub(estimate_tokens(messages)) + p.max_tokens;
        let max_tokens = autonomy::answer_budget(p.max_tokens, context, self.direct).min(free).max(p.max_tokens);
        let mut attempt = 0;
        loop {
            let call = self
                .client
                .chat(ChatRequest {
                    model: p.model,
                    messages,
                    tools: p.tools.clone(),
                    temperature: p.temperature,
                    max_tokens,
                    strip_thinking: strip,
                    extra_body: p.extra_body.clone(),
                });
            let res = match self.sources.and_then(|s| s.patience()) {
                Some(limit) => tokio::time::timeout(limit, call)
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("se agotó el tiempo de la petición esperando al modelo"))),
                None => call.await,
            };
            match res {
                Ok(r) => {
                    events::emit(AgentEvent::LlmCall {
                        agent: self.agent.clone(),
                        model: p.model.to_string(),
                        prompt_tokens: r.prompt_tokens,
                        completion_tokens: r.completion_tokens,
                        tps: r.tokens_per_sec,
                        ms: r.elapsed_ms,
                        finish_reason: r.finish_reason.clone(),
                        prompt_n: r.timings.prompt_n,
                        prompt_ms: r.timings.prompt_ms,
                        cache_n: r.timings.cache_n,
                    });
                    if !r.reasoning.trim().is_empty() {
                        events::emit(AgentEvent::Thinking {
                            agent: self.agent.clone(),
                            text: r.reasoning.clone(),
                        });
                    }
                    return Ok(r);
                }
                Err(e) if attempt < 2 && e.downcast_ref::<ContextOverflow>().is_some() => {
                    attempt += 1;
                    tui_hud::push_notice(self.depth, true, "⚠️ Contexto excedido en el servidor; compactando y reintentando.");
                    // 1er reintento a la mitad del presupuesto, 2º a un cuarto
                    self.loop_guard.note_compaction();
                    Self::fit_to_budget(messages, budget >> attempt);
                    if messages.len() >= 6 {
                        compact_ephemeral_history(messages);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Ejecuta una tool call validando argumentos y bucles; emite HUD + eventos.
    pub async fn run_tool(&mut self, tc: &ToolCall, step_label: &str) -> ToolOutput {
        let name = tc.function.name.as_str();
        if let Err(err_msg) = parse_valid_tool_args(&tc.function.arguments) {
            if let Some(out) = self.save_partial_write(tc, step_label).await {
                return out;
            }
            tui_hud::push_notice(
                self.depth,
                true,
                &format!("⚠️ Tool `{}` truncada/inválida en @{}; pidiendo reintento.", name, self.agent),
            );
            return ToolOutput { text: err_msg, ok: false, mutated: false };
        }
        // A partir de aquí todos los controles ven los mismos argumentos que recibirá la herramienta
        let mut fixed = tc.clone();
        match crate::tools::args::normalize(name, &tc.function.arguments, &self.mcp.schemas) {
            Ok(a) => fixed.function.arguments = a,
            Err(text) => return ToolOutput { text, ok: false, mutated: false },
        }
        let tc = &fixed;
        if let Some(msg) = self.sources.filter(|_| name != "copy_code").and_then(|s| s.check_write(name, &tc.function.arguments, &self.allowed, self.direct)) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} debe leer la fuente citada antes de escribir.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        if let Some(msg) = self.sources.and_then(|s| s.check_unfounded(name, &tc.function.arguments)) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} iba a escribir sobre algo que no existe en el proyecto.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        let file = tool_file(self.workspace, &tc.function.arguments);
        if let Some(msg) = self.blind_overwrite(name, file.as_deref()) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} iba a sobrescribir un archivo sin leerlo.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        if let Some(msg) = self.big_loss(name, file.as_deref(), &tc.function.arguments) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} iba a reducir un archivo a menos de la mitad.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        let retyped = self.retyped_sources(name, &tc.function.arguments);
        if let Some(from) = retyped.as_ref().filter(|_| !self.direct && !self.told_to_copy) {
            self.told_to_copy = true;
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} estaba reescribiendo código que ya existe.", self.agent));
            return ToolOutput {
                text: format!("[CÓDIGO YA EXISTENTE]: la mayor parte de lo que ibas a escribir ya está en {}; no se escribió nada, porque al teclearlo de memoria se pierden partes. Usa `copy_code` con esos archivos en `from`: los copia exactos. Si de verdad quieres tu versión, repite la escritura.", from),
                ok: false,
                mutated: false,
            };
        }
        if let Err(msg) = self.loop_guard.check_call(name, &tc.function.arguments) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ {}", msg));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }

        let (verb, target) = tui_hud::format_tool_target(name, &tc.function.arguments);
        tui_hud::push_action(self.depth, verb, &target, step_label);
        let path = serde_json::from_str::<Value>(&tc.function.arguments)
            .ok()
            .and_then(|v| v["path"].as_str().map(|s| s.to_string()));
        events::emit(AgentEvent::ToolStart {
            id: tc.id.clone(),
            agent: self.agent.clone(),
            tool: name.to_string(),
            title: format!("{} {}", verb, target),
            kind: events::tool_kind(name),
            path,
        });

        let t0 = Instant::now();
        let ctx = ToolCtx {
            workspace: self.workspace,
            config: self.config,
            agent: &self.agent,
            allowed: &self.allowed,
        };
        let mut out = if name.starts_with("mcp__") {
            let max_chars = self.config.context_budget.max_shell_output_chars;
            self.mcp.call(&self.agent, name, &tc.function.arguments, max_chars).await
        } else {
            execute_tool(&ctx, name, &tc.function.arguments).await
        };
        if let Some(s) = self.sources.filter(|_| out.ok) {
            s.note_tool(name, &tc.function.arguments);
        }
        if let (Some(s), true, "copy_code") = (self.sources, out.ok, name) {
            // Lo copiado es exacto: cuenta como fuente conocida, no como algo escrito de memoria
            let args: Value = serde_json::from_str(&tc.function.arguments).unwrap_or_default();
            for (p, _) in crate::tools::copy_sources(self.workspace, &args).unwrap_or_default() {
                s.note_tool("read_file", &serde_json::json!({ "path": p }).to_string());
                if let Ok(f) = self.workspace.join(&p).canonicalize() {
                    s.note_seen(&f);
                }
            }
        }
        if out.ok && (name == "read_file" || is_edit_tool(name)) {
            let file = tool_file(self.workspace, &tc.function.arguments);
            if let (Some(s), Some(f), true) = (self.sources, &file, is_edit_tool(name)) {
                s.note_page(f);
            }
            if let (Some(s), Some(f)) = (self.sources, &file) {
                s.note_seen(f);
            }
            self.known_files.extend(file);
        }
        self.loop_guard.note_result(name, &tc.function.arguments, &out.text, out.ok);
        if out.mutated {
            if name == "shell_exec" {
                self.loop_guard.note_shell();
            } else {
                self.loop_guard.note_mutation();
            }
        }
        if let Some(from) = retyped.filter(|_| out.ok && !self.told_to_copy) {
            self.told_to_copy = true;
            out.text.push_str(&format!("\n\n[CONSEJO]: gran parte de esto ya estaba en {}. Para lo que falte, `copy_code` lo copia exacto sin reescribirlo.", from));
        }
        if let Some(advice) = self.loop_guard.nudge() {
            tui_hud::push_notice(self.depth, false, &format!("🔁 @{}: varias consultas sin nada nuevo; se le avisa.", self.agent));
            out.text.push_str(&format!("\n\n{}", advice));
        }
        events::emit(AgentEvent::ToolEnd {
            id: tc.id.clone(),
            agent: self.agent.clone(),
            tool: name.to_string(),
            ok: out.ok,
            ms: t0.elapsed().as_millis(),
            preview: out.text.chars().take(600).collect(),
        });
        out
    }

    /// La respuesta se cortó a mitad de un archivo: guarda las líneas completas que sí llegaron para que
    /// el modelo siga desde ahí. Tirarlas cuesta minutos de generación en un equipo modesto.
    async fn save_partial_write(&mut self, tc: &ToolCall, step_label: &str) -> Option<ToolOutput> {
        let name = tc.function.name.as_str();
        if !matches!(name, "write_file" | "append_file") || !self.allowed.iter().any(|t| t == "append_file") {
            return None;
        }
        let (path, content) = partial_write(&tc.function.arguments)?;
        // Media versión nueva no puede reemplazar a un archivo que ya estaba completo
        if name == "write_file" && self.workspace.join(&path).exists() {
            return None;
        }
        let mut whole = tc.clone();
        whole.function.arguments = serde_json::json!({ "path": path, "content": content }).to_string();
        let mut out = Box::pin(self.run_tool(&whole, step_label)).await;
        if out.ok {
            tui_hud::push_notice(self.depth, true, &format!("✂️ Respuesta cortada: `{}` guardado hasta donde llegó.", path));
            let lines: Vec<&str> = content.lines().collect();
            out.text = format!(
                "[ARCHIVO INCOMPLETO]: tu respuesta llegó al límite de longitud. Se guardaron en `{}` las {} líneas completas que llegaron; las últimas son:\n{}\nNo las repitas: continúa justo después con `append_file`, en partes más cortas.",
                path,
                lines.len(),
                lines[lines.len().saturating_sub(6)..].join("\n")
            );
        }
        Some(out)
    }

    /// Archivos ya leídos que se están volviendo a teclear, para nombrárselos al modelo.
    fn retyped_sources(&self, tool: &str, raw_args: &str) -> Option<String> {
        if self.told_to_copy || !matches!(tool, "write_file" | "append_file") || !self.allowed.iter().any(|t| t == "copy_code") {
            return None;
        }
        let args: Value = serde_json::from_str(raw_args).ok()?;
        let target = self.workspace.join(args["path"].as_str()?);
        let target = target.canonicalize().unwrap_or(target);
        let mut known: Vec<PathBuf> = self.known_files.iter().cloned().collect();
        known.extend(self.sources.map(|s| s.seen()).unwrap_or_default());
        known.sort();
        known.dedup();
        let from = crate::tools::copy_code::retyped(args["content"].as_str()?, &target, &known)?;
        Some(from.iter().map(|f| format!("`{}`", crate::core::assignment::relative(self.workspace, f))).collect::<Vec<_>>().join(", "))
    }

    /// Reescribir de memoria un archivo grande suele dejar fuera la mayor parte. Se avisa una vez por archivo.
    fn big_loss(&mut self, tool: &str, file: Option<&Path>, raw_args: &str) -> Option<String> {
        const BIG: usize = 150;
        let file = file.filter(|f| tool == "write_file" && !self.shrink_told.contains(*f))?;
        let old = std::fs::read_to_string(file).ok()?.lines().count();
        let new = serde_json::from_str::<Value>(raw_args).ok()?["content"].as_str()?.lines().count();
        if old < BIG || new * 2 >= old {
            return None;
        }
        self.shrink_told.insert(file.to_path_buf());
        Some(format!(
            "[ERROR PÉRDIDA DE CONTENIDO]: el archivo tiene {} líneas y tu versión solo {}; no se escribió nada. Para corregir algo usa `apply_diff`, que conserva el resto. Si de verdad debe quedar así, repite la escritura.",
            old, new
        ))
    }

    /// `write_file` reemplaza el archivo entero: si ya existe, el agente debe haberlo leído.
    /// Cede tras unos avisos para no atascar a un modelo que no consigue cumplirlo.
    fn blind_overwrite(&mut self, tool: &str, file: Option<&Path>) -> Option<String> {
        let file = file?;
        if tool != "write_file" || self.known_files.contains(file) || !self.allowed.iter().any(|t| t == "read_file") {
            return None;
        }
        let size = std::fs::metadata(file).ok().filter(|m| m.is_file() && m.len() > 0)?.len();
        let blocks = self.blind_blocks.entry(file.to_path_buf()).or_default();
        if *blocks >= MAX_BLIND_BLOCKS {
            return None;
        }
        *blocks += 1;
        Some(format!(
            "[ERROR SOBRESCRITURA A CIEGAS]: el archivo ya existe ({} bytes) y no lo has leído; no se escribió nada. Ábrelo con `read_file` y luego cambia solo lo necesario con `apply_diff`, o reenvía `write_file` si de verdad debe reemplazarse entero.",
            size
        ))
    }
}

/// `(ruta, líneas completas)` de unos argumentos de escritura cortados a mitad de `content`.
fn partial_write(raw: &str) -> Option<(String, String)> {
    static PATH: OnceLock<Regex> = OnceLock::new();
    static CONTENT: OnceLock<Regex> = OnceLock::new();
    let path_re = PATH.get_or_init(|| Regex::new(r#"^\s*\{\s*"path"\s*:\s*("(?:[^"\\]|\\.)*")\s*,"#).unwrap());
    let content_re = CONTENT.get_or_init(|| Regex::new(r#"^\s*"content"\s*:\s*""#).unwrap());
    let p = path_re.captures(raw)?;
    let path: String = serde_json::from_str(&p[1]).ok()?;
    let rest = &raw[p.get(0)?.end()..];
    let body = &rest[content_re.find(rest)?.end()..];
    // Hasta el último salto de línea escapado (o real): lo que sigue puede estar a medias
    let cut = [body.rfind("\\n"), body.rfind('\n')].into_iter().flatten().max()?;
    let slashes = body[..cut].chars().rev().take_while(|c| *c == '\\').count();
    if slashes % 2 == 1 {
        return None;
    }
    let v = repair_json(&format!("{{\"c\":\"{}\"}}", &body[..cut]))?;
    let text = v["c"].as_str()?.to_string();
    (text.lines().count() >= 5).then(|| (path, text + "\n"))
}

/// Ruta canónica del argumento `path` (solo si el archivo existe).
fn tool_file(workspace: &Path, raw_args: &str) -> Option<PathBuf> {
    let args: Value = serde_json::from_str(raw_args).ok()?;
    workspace.join(args["path"].as_str()?).canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schemas_count_toward_the_prompt_budget() {
        let names: Vec<String> = ["read_file", "apply_diff", "write_file", "shell_exec", "search_code", "list_files"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let tools = Some(crate::tools::get_tools_schema(&names));
        let t = estimate_schema_tokens(&tools);
        // Varios cientos de tokens solo en schemas: en una ventana de 8K no es despreciable
        assert!(t > 300, "schemas estimados: {}", t);
        assert_eq!(estimate_schema_tokens(&None), 0);
    }

    #[test]
    fn shrink_keeps_recent_outputs() {
        let mut msgs = vec![
            ChatMessage::system("s"),
            ChatMessage::tool_result("a", "read_file", "x".repeat(5000)),
            ChatMessage::tool_result("b", "read_file", "y".repeat(5000)),
        ];
        let before = estimate_tokens(&msgs);
        assert!(shrink_tool_outputs(&mut msgs, 1, 100));
        assert!(msgs[1].content.as_ref().unwrap().len() < 200);
        assert_eq!(msgs[2].content.as_ref().unwrap().len(), 5000);
        assert!(estimate_tokens(&msgs) < before);
    }
}
