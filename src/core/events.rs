//! Bus de eventos del núcleo agéntico. Desacopla el progreso (thinking, herramientas, plan,
//! llamadas LLM) de la interfaz: la TUI pinta, ACP/MCP/proxy lo transmiten al cliente y la
//! traza JSONL (`.harness/traces/`) lo persiste para depurar y reproducir corridas.

use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Thinking { agent: String, text: String },
    ToolStart { id: String, agent: String, tool: String, title: String, kind: &'static str, path: Option<String> },
    ToolEnd { id: String, agent: String, tool: String, ok: bool, ms: u128, preview: String },
    LlmCall {
        agent: String,
        model: String,
        prompt_tokens: usize,
        completion_tokens: usize,
        tps: f64,
        ms: u128,
        finish_reason: String,
        /// Prefill y caché KV según llama-server (ausentes en otros backends).
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_n: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_ms: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_n: Option<usize>,
    },
    Plan { entries: Vec<(String, bool)> },
    Notice { text: String, warn: bool },
    SubagentDone { agent: String, status: String, steps: usize },
    Final { agent: String, text: String },
}

static BUS: OnceLock<broadcast::Sender<AgentEvent>> = OnceLock::new();
static TRACE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn bus() -> &'static broadcast::Sender<AgentEvent> {
    BUS.get_or_init(|| broadcast::channel(1024).0)
}

pub fn subscribe() -> broadcast::Receiver<AgentEvent> {
    bus().subscribe()
}

/// Activa la traza JSONL en `<workspace>/.harness/traces/run-<epoch>-<pid>.jsonl`.
pub fn enable_trace(workspace: &std::path::Path) {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = workspace.join(".harness").join("traces");
    if std::fs::create_dir_all(&dir).is_ok() {
        let slot = TRACE.get_or_init(|| Mutex::new(None));
        if let Ok(mut g) = slot.lock() {
            *g = Some(dir.join(format!("run-{}-{}.jsonl", started, std::process::id())));
        }
    }
}

fn write_trace(ev: &AgentEvent) {
    let Some(slot) = TRACE.get() else { return };
    let Ok(g) = slot.lock() else { return };
    let Some(path) = g.as_ref() else { return };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // Los eventos de thinking pueden ser enormes: se recortan en la traza.
    let mut v = serde_json::to_value(ev).unwrap_or_default();
    if let Some(t) = v.get_mut("text").and_then(|t| t.as_str().map(|s| s.to_string())) {
        if t.chars().count() > 2000 {
            v["text"] = serde_json::Value::String(t.chars().take(2000).collect::<String>() + "…");
        }
    }
    v["ts"] = serde_json::json!(ts);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", v);
    }
}

/// Aborta la tarea envuelta al soltarse (forwarders de eventos atados a una corrida cancelable).
pub struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn emit(ev: AgentEvent) {
    write_trace(&ev);
    let _ = bus().send(ev);
}

/// Clasificación ACP de cada herramienta (`read`, `edit`, `execute`, `search`, `fetch`, `think`, `other`).
pub fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "read_file" | "list_files" | "git_diff" | "bg_logs" | "list_skills" | "load_skill" => "read",
        "write_file" | "append_file" | "apply_diff" | "copy_code" | "update_plan" | "project_memory" => "edit",
        "shell_exec" | "bg_start" | "bg_kill" | "git_checkpoint" | "git_rollback" => "execute",
        "search_code" | "find_files" => "search",
        "web_rag" | "vision_inspect" | "serve_folder" => "fetch",
        "delegate_subagent" | "clarify" => "think",
        _ => "other",
    }
}
