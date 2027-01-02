//! Runtime compartido por todos los bucles agénticos (TI Manager, subagentes y modo directo):
//! - presupuesto de contexto **antes** de cada llamada (compacta en vez de dejar que el servidor falle),
//! - recuperación ante `ContextOverflow`,
//! - despacho de herramientas con validación de argumentos, loop guard, HUD y eventos.

use crate::core::assignment::{relative, GIVEN_WHOLE};
use crate::core::autonomy;
use crate::config::HarnessConfig;
use crate::core::client::{drop_past_reasoning, parse_valid_tool_args, ChatMessage, ChatRequest, ContextOverflow, LlamaClient, LlmResponse, ToolCall};
use crate::core::events::{self, AgentEvent};
use crate::core::loop_guard::{repair_json, LoopGuard};
use crate::core::source_gate::SourceGate;
use crate::core::subagent::{compact_ephemeral_history, compact_history_keeping, slim_written_files, FACT_LINE, NOTED};
use crate::interfaces::tui_hud;
use crate::tools::mcp_client::McpSession;
use crate::tools::web_rag::UNTRUSTED_BANNER;
use crate::tools::{execute_tool, is_edit_tool, web_pages, ToolCtx, ToolOutput};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};
use std::time::Instant;

/// Tokens de un texto: ~3,2 caracteres por token en código y español, pero uno por cifra. Contar las
/// cifras como letras dejaba un registro con fechas en la mitad de lo que ocupa, y desbordaba la ventana.
fn text_tokens(text: &str) -> usize {
    let digits = text.bytes().filter(u8::is_ascii_digit).count();
    (text.len() - digits) * 10 / 32 + digits
}

/// Estimación barata de tokens, con overhead por mensaje.
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    let tokens: usize = messages
        .iter()
        .map(|m| {
            m.content.as_deref().map_or(0, text_tokens)
                + m.reasoning_content.as_deref().map_or(0, text_tokens)
                + m.tool_calls
                    .as_ref()
                    .map(|tcs| tcs.iter().map(|t| text_tokens(&t.function.arguments) + text_tokens(&t.function.name) + 5).sum::<usize>())
                    .unwrap_or(0)
        })
        .sum();
    tokens + messages.len() * 8
}

/// Estimación de tokens de los schemas de tools enviados en cada llamada.
pub fn estimate_schema_tokens(tools: &Option<Vec<Value>>) -> usize {
    tools
        .as_ref()
        .and_then(|t| serde_json::to_string(t).ok())
        .map(|s| s.len() * 10 / 32)
        .unwrap_or(0)
}

/// Lo que ocupa el historial según el servidor. Su cuenta incluye los schemas, que el presupuesto ya
/// tiene descontados: sin restarlos aquí se resumiría con un tercio de una ventana de 16K libre.
fn history_tokens(used: usize, schemas: usize) -> usize {
    used.saturating_sub(schemas)
}

pub(crate) const NOTES_SYSTEM: &str = "Eliges qué líneas de un archivo hacen falta para una tarea. Respondes solo con sus números.";

/// Lecturas largas que el modelo ya vio y que están a punto de salir del contexto: (mensaje, ruta).
/// Las de archivos que luego cambió no cuentan: lo que decían ya no vale.
fn reads_to_note(messages: &[ChatMessage]) -> Vec<(usize, String)> {
    const MIN_CHARS: usize = 2400;
    let last = messages.iter().rposition(|m| m.role == "assistant").unwrap_or(0);
    let mut paths: HashMap<&str, String> = HashMap::new();
    let mut found: Vec<(usize, String)> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        for tc in m.tool_calls.iter().flatten() {
            let args: Value = serde_json::from_str(&tc.function.arguments).unwrap_or_default();
            if let Some(url) = args["url"].as_str().map(str::trim).filter(|u| !u.is_empty() && tc.function.name == "web_rag") {
                paths.insert(&tc.id, url.to_string());
            }
            let Some(path) = args["path"].as_str().map(|p| p.replace('\\', "/")) else { continue };
            if is_edit_tool(&tc.function.name) {
                found.retain(|(_, p)| *p != path);
            } else if tc.function.name == "read_file" {
                paths.insert(&tc.id, path);
            }
        }
        let Some(text) = m.content.as_ref().filter(|t| m.role == "tool" && i < last && t.len() > MIN_CHARS && (t.starts_with("Archivo: ") || is_web_page(t))) else { continue };
        if let Some(path) = m.tool_call_id.as_deref().and_then(|id| paths.get(id)) {
            // Releído: basta con anotar la última vez
            found.retain(|(j, p)| p != path || messages[*j].content.as_ref() != Some(text));
            found.push((i, path.clone()));
        }
    }
    found
}

fn is_web_page(text: &str) -> bool {
    text.strip_prefix(UNTRUSTED_BANNER).is_some_and(|t| t.trim_start().starts_with("[Fuente: "))
}

/// Resume cada página web con lo que dice, y lo que no dice, de lo que se ha buscado. Lo hace el programa:
/// preguntárselo al modelo cuesta releer la página entera, medio minuto o más en un equipo modesto.
fn digest_pages(messages: &mut [ChatMessage], reads: &mut Vec<(usize, String)>, request: &str) -> usize {
    let args = messages.iter().flat_map(|m| m.tool_calls.iter().flatten()).filter(|t| t.function.name == "web_rag");
    let asked: Vec<String> = args.filter_map(|t| serde_json::from_str::<Value>(&t.function.arguments).ok()?["query"].as_str().map(str::to_string)).collect();
    let asked = if asked.is_empty() { request.to_string() } else { asked.join(" ") };
    let before = reads.len();
    reads.retain(|(i, url)| {
        let Some(text) = messages[*i].content.as_deref().filter(|t| is_web_page(t)) else { return true };
        let facts: Vec<String> = web_pages::digest(text, &asked).iter().map(|l| format!("{}{} — {}", FACT_LINE, url, l)).collect();
        messages[*i].content = Some(format!("{} {}\n{}", NOTED, url, facts.join("\n")));
        false
    });
    before - reads.len()
}

/// Copia del resultado de `read_file` las líneas cuyos números señaló el modelo. Los números los pone
/// el modelo y el texto lo pone el archivo, así que un dato anotado no puede estar deformado.
fn quoted_lines(answer: &str, read: &str, path: &str) -> Vec<String> {
    const MAX_LINES: usize = 12;
    let source: HashMap<usize, &str> =
        read.lines().filter_map(|l| l.split_once(" | ").and_then(|(n, t)| Some((n.trim().parse().ok()?, t.trim())))).collect();
    let mut wanted: Vec<usize> = Vec::new();
    for part in answer.split(|c: char| !(c.is_ascii_digit() || c == '-')) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) else { continue };
        wanted.extend((a..=b.min(a.saturating_add(MAX_LINES))).filter(|n| source.get(n).is_some_and(|t| !t.is_empty())));
    }
    wanted.sort_unstable();
    wanted.dedup();
    let partial = wanted.len() >= MAX_LINES;
    wanted.truncate(MAX_LINES);
    let mut lines: Vec<String> =
        wanted.iter().map(|n| format!("{}{}:{} — {}", FACT_LINE, path, n, source[n].chars().take(240).collect::<String>())).collect();
    if partial {
        lines.push(format!("{}{}: puede haber MÁS líneas como estas; no las cuentes a partir de aquí: `search_code` da el total exacto", FACT_LINE, path));
    }
    lines
}

/// Archivos cuyo texto completo tiene el modelo delante. Cuenta las líneas que siguen en el historial:
/// lo resumido, lo recortado y lo leído a medias no vale para reescribir un archivo entero.
fn files_in_view(messages: &[ChatMessage], workspace: &Path) -> HashSet<PathBuf> {
    let mut paths: HashMap<&str, PathBuf> = HashMap::new();
    let mut seen: HashMap<PathBuf, (usize, HashSet<usize>)> = HashMap::new();
    let mut whole: HashSet<PathBuf> = HashSet::new();
    for m in messages {
        for tc in m.tool_calls.iter().flatten().filter(|t| t.function.name == "read_file") {
            paths.extend(tool_file(workspace, &tc.function.arguments).map(|f| (tc.id.as_str(), f)));
        }
        let Some(text) = m.content.as_deref() else { continue };
        if m.role == "user" {
            let given = text.lines().filter_map(|l| l.strip_prefix("--- ")?.strip_suffix(GIVEN_WHOLE));
            whole.extend(given.filter_map(|p| workspace.join(p).canonicalize().ok()));
        }
        let Some(file) = m.tool_call_id.as_deref().filter(|_| m.role == "tool").and_then(|id| paths.get(id)) else { continue };
        let Some((head, body)) = text.strip_prefix("Archivo: ").and_then(|t| t.split_once('\n')) else { continue };
        let Some(total) = head.rsplit(' ').next().and_then(|n| n.trim_end_matches(')').parse::<usize>().ok()) else { continue };
        let mut lines: Vec<usize> = body.lines().filter_map(|l| l.split_once(" | ")?.0.trim().parse().ok()).collect();
        if text.ends_with(OLD_CUT) {
            // La última línea que queda está partida
            lines.pop();
        }
        let entry = seen.entry(file.clone()).or_default();
        if entry.0 != total {
            *entry = (total, HashSet::new());
        }
        entry.1.extend(lines);
    }
    whole.extend(seen.into_iter().filter(|(_, (total, lines))| lines.len() >= *total).map(|(f, _)| f));
    whole
}

/// Final de una salida antigua recortada.
const OLD_CUT: &str = "… [salida antigua recortada]";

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
            if c.chars().count() > max_chars && !c.starts_with(NOTED) {
                let head: String = c.chars().take(max_chars).collect();
                *c = format!("{}{}", head, OLD_CUT);
                changed = true;
            }
        }
    }
    changed
}

/// Índices de los resultados que el modelo aún no ha visto: los posteriores a su último mensaje.
fn unseen_outputs(messages: &[ChatMessage]) -> Vec<usize> {
    let from = messages.iter().rposition(|m| m.role == "assistant").map_or(0, |i| i + 1);
    (from..messages.len()).filter(|&i| messages[i].role == "tool").collect()
}

const HELD: &str = "[NO ENTREGADO] Este resultado no cabe junto a los anteriores: TODAVÍA NO HAS VISTO su contenido, así que no concluyas nada sobre él. Anota lo que necesites de los que sí ves y vuelve a pedir este solo.";

/// Si lo recién leído no cabe, entrega los primeros resultados y dice cuáles faltan. Recortarlos sin
/// más haría creer al modelo que esos archivos no traen lo que busca.
fn hold_back_unseen(messages: &mut [ChatMessage], budget: usize) -> bool {
    let unseen = unseen_outputs(messages);
    let mut changed = false;
    for &i in unseen.iter().skip(1).rev() {
        if estimate_tokens(messages) <= budget {
            return changed;
        }
        if messages[i].content.as_ref().is_some_and(|c| c.len() > HELD.len()) {
            messages[i].content = Some(HELD.to_string());
            changed = true;
        }
    }
    let over = estimate_tokens(messages).saturating_sub(budget);
    let Some(c) = unseen.first().filter(|_| over > 0).and_then(|&i| messages[i].content.as_mut()) else {
        return changed;
    };
    let keep = c.len().saturating_sub(over * 4 + 400).max(400);
    if keep >= c.len() {
        return changed;
    }
    let mut end = (0..=keep).rev().find(|&n| c.is_char_boundary(n)).unwrap_or(0);
    end = c[..end].rfind('\n').unwrap_or(end);
    let missing = c[end..].lines().count();
    *c = format!("{}\n[CORTADO AQUÍ] No cabe entero: faltan unas {missing} líneas que TODAVÍA NO HAS VISTO. Pide ese tramo antes de concluir nada sobre él.", &c[..end]);
    true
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
    /// Avisos dados de que los documentos se abren con `read_file`.
    document_hints: u8,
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
    /// Archivos que el modelo tenía enteros a la vista en su última respuesta.
    in_view: Option<HashSet<PathBuf>>,
    /// Los que escribió él mismo: reescribirlos es cosa suya.
    authored: HashSet<PathBuf>,
    /// Los que ya se le devolvieron antes de reemplazarlos. Se olvida al volver a leerlos.
    returned: HashSet<PathBuf>,
    /// Enlaces citados sin abrir de los que ya se le avisó.
    cited: HashSet<String>,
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
            document_hints: 0,
            sources: None,
            direct: false,
            known_files: HashSet::new(),
            blind_blocks: HashMap::new(),
            shrink_told: HashSet::new(),
            in_view: None,
            authored: HashSet::new(),
            returned: HashSet::new(),
            cited: HashSet::new(),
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
            let unseen = unseen_outputs(messages).len();
            changed |= shrink_tool_outputs(messages, unseen.max(2), 1200);
        }
        if estimate_tokens(messages) > budget && messages.len() >= 6 {
            compact_history_keeping(messages, budget / 4);
            changed = true;
        }
        if estimate_tokens(messages) > budget {
            let unseen = unseen_outputs(messages).len();
            changed |= shrink_tool_outputs(messages, unseen, 400);
        }
        if estimate_tokens(messages) > budget {
            changed |= drop_old_reasoning(messages, 0);
        }
        if estimate_tokens(messages) > budget {
            changed |= hold_back_unseen(messages, budget);
        }
        changed
    }

    /// Antes de que una lectura salga del contexto, el modelo señala qué líneas necesita y el programa
    /// las conserva. Sin esto lo leído se olvida, y se relee sin fin o se rellena con invenciones.
    pub async fn note_reads(&mut self, messages: &mut [ChatMessage], p: &LlmParams<'_>) {
        const MAX_READS: usize = 6;
        let mut reads = reads_to_note(messages);
        let goal = messages.iter().skip(1).find(|m| m.role == "user").and_then(|m| m.content.clone()).unwrap_or_default();
        let pages = digest_pages(messages, &mut reads, &goal);
        if pages > 0 {
            tui_hud::push_notice(self.depth, false, &format!("📝 @{}: anotado lo útil de {} página(s) web antes de aliviar el contexto", self.agent, pages));
        }
        if reads.is_empty() || self.sources.is_some_and(|s| s.time_is_up()) {
            return;
        }
        let request: String = goal.chars().take(3000).collect();
        // Señalar líneas no necesita pensar, y pensarlo gastaría la respuesta entera
        let mut extra = p.extra_body.clone();
        if let Some(kwargs) = extra.as_mut().and_then(|e| e.get_mut("chat_template_kwargs")).filter(|k| k.is_object()) {
            kwargs["enable_thinking"] = Value::Bool(false);
        }
        let mut kept = 0;
        for (i, path) in reads.into_iter().rev().take(MAX_READS) {
            let Some(read) = messages[i].content.clone() else { continue };
            let ask = [
                ChatMessage::system(NOTES_SYSTEM),
                ChatMessage::user(format!(
                    "TAREA:\n{request}\n\n{read}\n\nEste texto se va a retirar. ¿Qué líneas contienen datos necesarios para la TAREA? Responde solo con sus números separados por comas, 12 como máximo, o 0 si ninguna."
                )),
            ];
            let call = self.client.chat(ChatRequest {
                model: p.model,
                messages: &ask,
                tools: None,
                temperature: p.temperature,
                max_tokens: 1024,
                strip_thinking: true,
                extra_body: extra.clone(),
            });
            let Ok(Ok(r)) = tokio::time::timeout(std::time::Duration::from_secs(180), call).await else { break };
            let lines = quoted_lines(&r.content, &read, &path);
            if !lines.is_empty() {
                kept += lines.len().min(12);
                messages[i].content = Some(format!("{} {}\n{}", NOTED, path, lines.join("\n")));
            }
        }
        if kept > 0 {
            tui_hud::push_notice(self.depth, false, &format!("📝 @{}: {} líneas útiles anotadas antes de aliviar el contexto", self.agent, kept));
        }
    }

    /// Alivio del contexto de un modelo que trabaja por su cuenta: primero suelta lo que ya está en
    /// disco y solo resume el resto si no basta. Resumir de más obliga a releer las fuentes.
    pub async fn relieve_direct(&mut self, messages: &mut Vec<ChatMessage>, p: &LlmParams<'_>, used: usize) -> Option<&'static str> {
        let limit = self.prompt_budget(p.model, p.max_tokens, &p.tools).await * 9 / 10;
        let before = estimate_tokens(messages);
        if history_tokens(used, estimate_schema_tokens(&p.tools)).max(before) < limit {
            return None;
        }
        drop_old_reasoning(messages, 2);
        slim_written_files(messages);
        if estimate_tokens(messages) * 10 < limit * 7 {
            return Some("archivos ya escritos retirados del contexto");
        }
        self.note_reads(messages, p).await;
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
        if estimate_tokens(messages) > budget {
            self.note_reads(messages, p).await;
        }
        if Self::fit_to_budget(messages, budget) {
            self.loop_guard.note_compaction();
            if unseen_outputs(messages).iter().any(|&i| messages[i].content.as_ref().is_some_and(|c| c.starts_with(HELD))) {
                self.loop_guard.forget_results();
            }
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
                    self.in_view = Some(files_in_view(messages, self.workspace));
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
        // Un archivo del proyecto no está en internet: se abre aquí y su nombre no sale del equipo
        let local = (name == "web_rag" && self.allowed.iter().any(|t| t == "read_file"))
            .then(|| project_file(self.workspace, &fixed.function.arguments))
            .flatten();
        if let Some(path) = &local {
            fixed.function.name = "read_file".into();
            fixed.function.arguments = serde_json::json!({ "path": path }).to_string();
        }
        // Y al revés: una dirección de internet no es un archivo
        let remote = (name == "read_file" && self.allowed.iter().any(|t| t == "web_rag"))
            .then(|| serde_json::from_str::<Value>(&fixed.function.arguments).ok()?["path"].as_str().map(str::to_string))
            .flatten()
            .filter(|p| p.starts_with("https://") || p.starts_with("http://"));
        if let Some(url) = &remote {
            fixed.function.name = "web_rag".into();
            fixed.function.arguments = serde_json::json!({ "url": url }).to_string();
        }
        let tc = &fixed;
        let name = tc.function.name.as_str();
        if let Some(msg) = self.sources.filter(|_| name != "copy_code").and_then(|s| s.check_write(name, &tc.function.arguments, &self.allowed, self.direct)) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} debe leer la fuente citada antes de escribir.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        if let Some(msg) = self.sources.and_then(|s| s.check_unfounded(name, &tc.function.arguments)) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} iba a escribir sobre algo que no existe en el proyecto.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        let file = tool_file(self.workspace, &tc.function.arguments);
        // Antes que los demás avisos: ninguno de ellos haría válida esta escritura
        let target = serde_json::from_str::<Value>(&tc.function.arguments).ok().filter(|_| is_edit_tool(name));
        if let Some(text) = target.as_ref().and_then(|a| a["path"].as_str()).and_then(crate::tools::documents::not_writable) {
            return ToolOutput { text, ok: false, mutated: false };
        }
        if let Some(msg) = self.blind_overwrite(name, file.as_deref()) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ @{} iba a sobrescribir un archivo sin leerlo.", self.agent));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }
        if let Some(msg) = self.forgotten_rewrite(name, file.as_deref()) {
            tui_hud::push_notice(self.depth, false, &format!("📄 @{} iba a reescribir de memoria un archivo; se le devuelve su texto actual.", self.agent));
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
            if let Some(f) = &file {
                match name {
                    "read_file" => self.returned.remove(f),
                    "write_file" => self.authored.insert(f.clone()),
                    _ => false,
                };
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
        if let Some(path) = local {
            out.text.push_str(&format!("\n\n[NOTA]: `{}` es un archivo del proyecto y se abrió con `read_file`; `web_rag` es solo para internet.", path));
        }
        if remote.is_some() {
            out.text.push_str("\n\n[NOTA]: es una dirección de internet y se abrió con `web_rag`; `read_file` es solo para archivos.");
        }
        if let Some(from) = retyped.filter(|_| out.ok && !self.told_to_copy) {
            self.told_to_copy = true;
            out.text.push_str(&format!("\n\n[CONSEJO]: gran parte de esto ya estaba en {}. Para lo que falte, `copy_code` lo copia exacto sin reescribirlo.", from));
        }
        if let Some(hint) = self.document_hint(name, &tc.function.arguments, &out.text) {
            out.text.push_str(hint);
        }
        if out.ok && name != "web_rag" && !is_edit_tool(name) {
            web_pages::note_given(&out.text);
        }
        if let Some(links) = self.unopened_links(name, &tc.function.arguments).filter(|_| out.ok) {
            out.text.push_str(&format!("\n\n[ENLACES SIN ABRIR]: {}. El archivo está escrito. Abre con `web_rag` los que respalden un dato y corrige lo que no coincida, o márcalos «sin confirmar».", links));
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

    /// Los modelos suelen abrir los documentos con un programa de Python, que puede no estar o mirar solo la
    /// primera hoja. Se dice al verlos en la carpeta y, si aun así van a hacerlo, otra vez. Nunca más.
    fn document_hint(&mut self, tool: &str, raw_args: &str, out: &str) -> Option<&'static str> {
        static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.(docx|xlsx|xlsm|xls|pptx|pdf|ods|odt)\b").unwrap());
        static LIBS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(openpyxl|xlrd|read_excel|docx2txt|pypdf2?|pdfplumber|pdftotext|import docx|from docx|from pptx)\b").unwrap());
        if tool == "read_file" && R.is_match(raw_args) {
            self.document_hints = 2;
        }
        let due = match tool {
            "list_files" | "find_files" => self.document_hints == 0 && R.is_match(out),
            "shell_exec" | "write_file" => self.document_hints < 2 && LIBS.is_match(raw_args),
            _ => false,
        };
        if !due || !self.allowed.iter().any(|t| t == "read_file") {
            return None;
        }
        self.document_hints = if tool.ends_with("_files") { 1 } else { 2 };
        Some("\n[CONSEJO]: `read_file` abre directamente Word, Excel, PowerPoint y PDF, con todas sus hojas y páginas; no hace falta un programa para leerlos.")
    }

    /// Enlaces que un documento recién escrito da como fuente sin que nadie los abriera.
    fn unopened_links(&mut self, tool: &str, raw_args: &str) -> Option<String> {
        if !matches!(tool, "write_file" | "append_file" | "apply_diff") {
            return None;
        }
        let args: Value = serde_json::from_str(raw_args).ok()?;
        let path = args["path"].as_str()?.to_lowercase();
        let text = args["content"].as_str().or(args["replace"].as_str())?;
        [".md", ".txt", ".rst", ".adoc"].iter().any(|e| path.ends_with(e)).then(|| web_pages::unopened_note(text, &mut self.cited)).flatten()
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
        Some(from.iter().map(|f| format!("`{}`", relative(self.workspace, f))).collect::<Vec<_>>().join(", "))
    }

    /// Reescribir de memoria un archivo grande suele dejar fuera la mayor parte. Se avisa una vez por archivo.
    fn big_loss(&mut self, tool: &str, file: Option<&Path>, raw_args: &str) -> Option<String> {
        const BIG: usize = 150;
        let file = file.filter(|f| tool == "write_file" && !self.shrink_told.contains(*f))?;
        let old = crate::tools::fsutil::read_text(file).ok()?.content.lines().count();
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

    /// El modelo leyó el archivo, pero su texto ya salió del contexto: lo que escriba saldrá de su memoria,
    /// con datos inventados que nadie nota. Se le devuelve una vez; si insiste, se respeta.
    fn forgotten_rewrite(&mut self, tool: &str, file: Option<&Path>) -> Option<String> {
        const MAX_CHARS: usize = 12_000;
        let file = file.filter(|f| tool == "write_file" && self.known_files.contains(*f))?;
        if self.authored.contains(file) || self.returned.contains(file) || self.in_view.as_ref()?.contains(file) {
            return None;
        }
        let text = crate::tools::fsutil::read_text(file).ok()?.content;
        if text.trim().is_empty() {
            return None;
        }
        self.returned.insert(file.to_path_buf());
        // Con un aviso basta: el de pérdida de contenido diría lo mismo
        self.shrink_told.insert(file.to_path_buf());
        let name = relative(self.workspace, file);
        let intro = format!("[AÚN NO SE ESCRIBIÓ NADA]: el texto completo de `{}` ya no está en tu contexto, y reescribirlo de memoria cambia datos sin que se note.", name);
        Some(if text.len() > MAX_CHARS {
            format!("{} Es largo ({} líneas): lee el tramo que vas a cambiar y usa `apply_diff`, que conserva el resto. Si aun así quieres reemplazarlo entero, repite la escritura.", intro, text.lines().count())
        } else {
            format!(
                "{} Está así:\n--- {} ---\n{}\n--- fin ---\nVuelve a enviar `write_file` a partir de este texto: conserva sus nombres, valores y mensajes, salvo lo que la tarea pida cambiar. Si tu versión ya era correcta, repítela.",
                intro, name, text.trim_end()
            )
        })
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

/// Archivo del proyecto que se pidió a `web_rag` por error, con su ruta relativa.
fn project_file(workspace: &Path, raw_args: &str) -> Option<String> {
    let args: Value = serde_json::from_str(raw_args).ok()?;
    let asked = ["url", "query"].iter().find_map(|k| args[*k].as_str().map(str::trim).filter(|t| !t.is_empty()))?;
    let path = asked.strip_prefix("file:///").or_else(|| asked.strip_prefix("file://")).unwrap_or(asked);
    let root = workspace.canonicalize().ok()?;
    let file = root.join(path).canonicalize().ok().filter(|f| f.is_file() && f.starts_with(&root))?;
    Some(relative(workspace, &file))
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
    fn a_log_full_of_digits_is_not_underestimated() {
        // Medido con Qwen3.5-4B: 200 líneas así son 6494 tokens; con ~3,2 caracteres por token salían 3347
        let log: String = (0..200).map(|i| format!("{:4} | 2026-05-{:02}T{:02}:{:02}:00 INFO norte riego en curso\n", i + 1, i / 24 + 1, i % 24, i * 7 % 60)).collect();
        let n = text_tokens(&log);
        assert!((5200..7800).contains(&n), "{n}");
        assert_eq!(text_tokens(&"palabra ".repeat(400)), 1000, "el texto normal no cambia");
    }

    #[test]
    fn tool_schemas_are_not_counted_twice() {
        // 16K, 4096 de respuesta y 2500 de schemas: caben unos 8300 de historial, 10800 con schemas
        let limit = (16384 - 4096 - 512 - 2500) * 9 / 10;
        assert!(history_tokens(8600, 2500) < limit, "aún queda sitio");
        assert!(history_tokens(11000, 2500) >= limit, "ya toca aliviar");
    }

    #[test]
    fn noted_lines_are_copied_from_the_file_and_survive_summaries() {
        let body = |n: usize| {
            let mut t = format!("Archivo: d/{n}.md (Mostrando líneas 1..90 de 90)\n");
            t.extend((1..=90).map(|l| if l == 60 { format!("  {l} | Causa confirmada: fallo {n}.\n") } else { format!("  {l} | {l} ronda con lectura normal y sin cambios\n") }));
            t
        };
        let step = |id: &str, tool: &str, path: &str, out: String| {
            let mut a = ChatMessage::assistant("");
            a.tool_calls = Some(vec![crate::core::client::ToolCall {
                id: id.into(),
                call_type: "function".into(),
                function: crate::core::client::FunctionCall { name: tool.into(), arguments: serde_json::json!({ "path": path }).to_string() },
            }]);
            [a, ChatMessage::tool_result(id, tool, out)]
        };
        let mut msgs = vec![ChatMessage::system("s"), ChatMessage::user("resume las causas")];
        for n in 1..=3 {
            msgs.extend(step(&n.to_string(), "read_file", &format!("d/{n}.md"), body(n)));
        }
        let reads = reads_to_note(&msgs);
        assert_eq!(reads.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["d/1.md", "d/2.md"], "lo último aún no lo ha visto");

        let lines = quoted_lines("Líneas 60, 999 y 0", &body(1), "d/1.md");
        assert_eq!(lines, ["- DATO d/1.md:60 — Causa confirmada: fallo 1."], "solo líneas que existen, con el texto del archivo");
        assert!(quoted_lines("0", &body(1), "d/1.md").is_empty());
        assert_eq!(quoted_lines("5-7", &body(1), "d/1.md").len(), 3);
        let many = quoted_lines("1-40", &body(1), "d/1.md");
        assert!(many.len() == 13 && many[12].contains("puede haber MÁS"), "un apunte parcial lo dice");

        for (i, path) in reads {
            let l = quoted_lines("60", msgs[i].content.as_ref().unwrap(), &path);
            msgs[i].content = Some(format!("{} {}\n{}", NOTED, path, l.join("\n")));
        }
        for round in 4..=6 {
            compact_history_keeping(&mut msgs, 0);
            msgs.extend(step(&round.to_string(), "list_files", "d", "x".into()));
            msgs.extend(step(&format!("b{round}"), "list_files", "d", "x".into()));
        }
        let memory = msgs[2].content.clone().unwrap();
        assert!((1..=2).all(|n| memory.matches(&format!("- DATO d/{n}.md:60 — Causa confirmada: fallo {n}.")).count() == 1), "{memory}");

        // Lo leído en internet se conserva igual, y también que una página no servía
        let page = format!("{}\n[Fuente: https://a.dev/uso | HTTP 200 | parte 1/1]\n\n# Uso\n{}\n`init`, `run`, `hint`", UNTRUSTED_BANNER, "relleno\n".repeat(400));
        let mut web = vec![ChatMessage::system("s"), ChatMessage::user("u")];
        for id in ["1", "2"] {
            web.extend(step(id, "web_rag", "", page.clone()));
            let args = serde_json::json!({ "url": "https://a.dev/uso" }).to_string();
            let n = web.len() - 2;
            web[n].tool_calls.as_mut().unwrap()[0].function.arguments = args;
        }
        assert_eq!(reads_to_note(&web), [(3, "https://a.dev/uso".to_string())]);
        let mut reads = reads_to_note(&web);
        assert_eq!(digest_pages(&mut web, &mut reads, "rustlings export: qué hace hint"), 1);
        let noted = web[3].content.clone().unwrap();
        assert!(reads.is_empty() && noted.contains("- DATO https://a.dev/uso — `init`, `run`, `hint`"), "{noted}");
        assert!(noted.contains("leída (parte 1/1); en lo leído no sale: ") && noted.contains("export") && noted.len() < 400, "{noted}");

        // Un archivo que después cambió no necesita apuntes
        let mut edited = vec![ChatMessage::system("s"), ChatMessage::user("u")];
        edited.extend(step("1", "read_file", "d/1.md", body(1)));
        edited.extend(step("2", "write_file", "d/1.md", "[OK]".into()));
        assert!(reads_to_note(&edited).is_empty());
    }

    #[test]
    fn a_project_file_asked_to_the_web_is_recognised() {
        let ws = std::env::temp_dir().join(format!("oai_local_{}", std::process::id()));
        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::write(ws.join("docs/a.md"), "x").unwrap();
        let ask = |k: &str, v: &str| project_file(&ws, &serde_json::json!({ k: v }).to_string());
        let full = format!("file:///{}", ws.join("docs/a.md").to_string_lossy().trim_start_matches('/').replace('\\', "/"));
        if cfg!(windows) {
            assert_eq!(ask("url", &full).as_deref(), Some("docs/a.md"));
        }
        assert_eq!(ask("url", "docs/a.md").as_deref(), Some("docs/a.md"));
        assert_eq!(ask("query", "docs/a.md").as_deref(), Some("docs/a.md"));
        for no in ["https://example.com/docs/a.md", "docs", "no-existe.md", "cómo leer a.md", "../fuera.md"] {
            assert!(ask("url", no).is_none(), "{no}");
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn only_what_is_still_whole_counts_as_in_view() {
        let ws = std::env::temp_dir().join(format!("oai_vista_{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        for n in ["a.js", "b.js", "c.js"] {
            std::fs::write(ws.join(n), "x\n").unwrap();
        }
        let f = |n: &str| ws.join(n).canonicalize().unwrap();
        let body = |a: usize, b: usize| {
            format!("Archivo: a.js (Mostrando líneas {a}..{b} de 90)\n") + &(a..=b).map(|l| format!("{l:4} | const v{l} = {l}; // valor de la línea\n")).collect::<String>()
        };
        let read = |id: &str, path: &str, out: String| {
            let mut a = ChatMessage::assistant("");
            a.tool_calls = Some(vec![crate::core::client::ToolCall {
                id: id.into(),
                call_type: "function".into(),
                function: crate::core::client::FunctionCall { name: "read_file".into(), arguments: serde_json::json!({ "path": path }).to_string() },
            }]);
            [a, ChatMessage::tool_result(id, "read_file", out)]
        };
        let mut msgs = vec![ChatMessage::system("s"), ChatMessage::user("--- c.js (completo) ---\nx")];
        msgs.extend(read("1", "a.js", body(1, 50)));
        assert_eq!(files_in_view(&msgs, &ws), HashSet::from([f("c.js")]), "a medias no vale");
        msgs.extend(read("2", "a.js", body(51, 90)));
        msgs.extend(read("3", "b.js", body(1, 90)));
        assert_eq!(files_in_view(&msgs, &ws), HashSet::from([f("a.js"), f("b.js"), f("c.js")]));
        shrink_tool_outputs(&mut msgs, 1, 600);
        assert_eq!(files_in_view(&msgs, &ws), HashSet::from([f("b.js"), f("c.js")]), "lo recortado ya no está");
        compact_history_keeping(&mut msgs, 0);
        assert!(!files_in_view(&msgs, &ws).contains(&f("a.js")));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn unseen_results_are_never_cut_in_silence() {
        let body = |n: usize| (0..120).map(|l| format!("{l} informe {n}: lectura normal\n")).collect::<String>();
        let mut msgs = vec![ChatMessage::system("s"), ChatMessage::user("resume"), ChatMessage::assistant("leo")];
        msgs.extend((1..=5).map(|n| ChatMessage::tool_result(n.to_string(), "read_file", body(n))));
        let budget = estimate_tokens(&msgs) / 2;
        assert!(AgentRunner::fit_to_budget(&mut msgs, budget));
        assert!(estimate_tokens(&msgs) <= budget);
        let text = |i: usize| msgs[i + 2].content.clone().unwrap();
        assert_eq!(text(1), body(1), "lo que cabe llega entero");
        assert!(text(5).starts_with("[NO ENTREGADO]"));
        assert!((1..=5).all(|n| text(n) == body(n) || text(n).starts_with("[NO ENTREGADO]")));

        // Un único resultado enorme se corta diciendo cuánto falta
        let mut one = vec![ChatMessage::system("s"), ChatMessage::user("lee"), ChatMessage::assistant("leo")];
        one.push(ChatMessage::tool_result("a", "read_file", body(1).repeat(4)));
        let budget = estimate_tokens(&one) / 2;
        AgentRunner::fit_to_budget(&mut one, budget);
        assert!(estimate_tokens(&one) <= budget);
        assert!(one[3].content.as_ref().unwrap().contains("[CORTADO AQUÍ]"));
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
