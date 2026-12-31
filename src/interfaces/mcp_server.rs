//! Servidor MCP (Model Context Protocol, JSON-RPC 2.0 sobre stdio).
//! - Lectura asíncrona; cada `tools/call` corre en su propia tarea (ping y cancelación siguen vivos).
//! - `notifications/progress` si el cliente envía `_meta.progressToken`.
//! - `notifications/cancelled` aborta la corrida (los procesos hijos mueren con `kill_on_drop`).
//! - stdout es exclusivo del protocolo; los logs del harness van a stderr.

use crate::config::HarnessConfig;
use crate::core::client::LlamaClient;
use crate::core::events::{self, AgentEvent};
use crate::core::orchestrator::run_orchestrator;
use crate::core::subagent::run_disposable_subagent;
use crate::core::{checkpoint, RUN_LOCK};
use crate::skills::format_skills_catalog;
use crate::tools::vision_cdp::tool_vision_inspect;
use crate::tools::web_rag::tool_web_rag;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

struct Shared {
    config: HarnessConfig,
    workspace: PathBuf,
    client: LlamaClient,
    out: mpsc::UnboundedSender<Value>,
    running: Mutex<HashMap<String, tokio::task::AbortHandle>>,
}

pub async fn run_mcp_stdio_server(config: &HarnessConfig, workspace: &Path) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let shared = Arc::new(Shared {
        config: config.clone(),
        workspace: workspace.to_path_buf(),
        client: LlamaClient::new(config.server.clone())?,
        out: tx,
        running: Mutex::new(HashMap::new()),
    });

    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = rx.recv().await {
            let line = format!("{}\n", msg);
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let _ = shared.out.send(json!({
                    "jsonrpc": "2.0", "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                }));
                continue;
            }
        };
        handle_message(&shared, req);
    }

    drop(shared);
    let _ = writer.await;
    Ok(())
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

fn reply(shared: &Shared, id: Value, result: Value) {
    let _ = shared.out.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn reply_err(shared: &Shared, id: Value, code: i64, msg: impl Into<String>) {
    let _ = shared.out.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg.into() } }));
}

fn handle_message(shared: &Arc<Shared>, req: Value) {
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let id = req.get("id").cloned();
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notificaciones (sin id)
    let Some(id) = id else {
        if method == "notifications/cancelled" {
            let key = id_key(&params["requestId"]);
            if let Some(h) = shared.running.lock().ok().and_then(|mut m| m.remove(&key)) {
                h.abort();
            }
        }
        return;
    };

    match method.as_str() {
        "initialize" => {
            let requested = params["protocolVersion"].as_str().unwrap_or("");
            let version = if SUPPORTED_VERSIONS.contains(&requested) { requested } else { SUPPORTED_VERSIONS[0] };
            reply(
                shared,
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false }, "resources": {}, "prompts": {} },
                    "serverInfo": { "name": "opened-ai", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Agentes locales (llama.cpp/llama-swap). `oai_run_ti_manager` para tareas completas; `oai_delegate_subagent` para una subtarea acotada."
                }),
            );
        }
        "ping" => reply(shared, id, json!({})),
        "tools/list" => reply(shared, id, json!({ "tools": mcp_tools_catalog(&shared.config) })),
        "tools/call" => {
            let shared2 = Arc::clone(shared);
            let key = id_key(&id);
            let id2 = id.clone();
            let task = tokio::spawn(async move {
                let tool = params["name"].as_str().unwrap_or("").to_string();
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let progress_token = params["_meta"]["progressToken"].clone();
                let (is_error, text) = handle_tool_call(&shared2, &tool, &args, progress_token).await;
                if let Ok(mut m) = shared2.running.lock() {
                    m.remove(&id_key(&id2));
                }
                reply(
                    &shared2,
                    id2,
                    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
                );
            });
            if let Ok(mut m) = shared.running.lock() {
                m.insert(key, task.abort_handle());
            }
        }
        "resources/list" => reply(shared, id, json!({ "resources": [] })),
        "prompts/list" => reply(shared, id, json!({ "prompts": [] })),
        _ => reply_err(shared, id, -32601, format!("Method not found: {}", method)),
    }
}

fn mcp_tools_catalog(config: &HarnessConfig) -> Vec<Value> {
    let mut agents: Vec<&String> = config.agents.keys().filter(|k| *k != "ti_manager").collect();
    agents.sort();
    vec![
        json!({
            "name": "oai_run_ti_manager",
            "title": "Opened-AI: TI Manager",
            "description": "Ejecuta una tarea completa: el TI Manager local planifica y delega en subagentes con contexto desechable.",
            "inputSchema": {
                "type": "object",
                "properties": { "goal": { "type": "string", "description": "Objetivo de ingeniería" } },
                "required": ["goal"]
            },
            "annotations": { "destructiveHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "oai_delegate_subagent",
            "title": "Opened-AI: subagente",
            "description": "Invoca un subagente local especializado sobre una subtarea acotada.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_name": { "type": "string", "enum": agents },
                    "task_brief": { "type": "string", "description": "Tarea autocontenida" },
                    "context_hints": { "type": "string", "description": "Rutas o contexto opcional" }
                },
                "required": ["agent_name", "task_brief"]
            },
            "annotations": { "destructiveHint": true }
        }),
        json!({
            "name": "oai_rollback",
            "title": "Opened-AI: deshacer",
            "description": "Restaura el workspace al último checkpoint automático (o al indicado).",
            "inputSchema": {
                "type": "object",
                "properties": { "checkpoint": { "type": "string", "description": "Ref o hash opcional" } }
            },
            "annotations": { "destructiveHint": true, "idempotentHint": true }
        }),
        json!({
            "name": "oai_vision_inspect",
            "title": "Opened-AI: inspección visual",
            "description": "Mide una URL/HTML en un navegador headless con el viewport emulado (desbordes, contraste WCAG, anclas rotas, errores de consola), guarda la captura y, si el servidor tiene un modelo multimodal, añade su dictamen visual. Devuelve error si la imagen no pudo ser analizada.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "URL, .html o imagen" },
                    "viewport": { "type": "string", "description": "mobile | tablet | desktop (o los definidos en vision.viewports) o ANCHOxALTO, p. ej. 390x844" },
                    "prompt": { "type": "string" }
                },
                "required": ["target"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "oai_web_rag",
            "title": "Opened-AI: web RAG",
            "description": "Búsqueda técnica web o extracción de una URL a Markdown limpio.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string" }, "url": { "type": "string" } }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true }
        }),
        json!({
            "name": "oai_catalog",
            "title": "Opened-AI: catálogo",
            "description": "Lista agentes configurados y skills instaladas.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        }),
    ]
}

/// Reenvía eventos del núcleo como `notifications/progress` mientras dure la corrida.
fn spawn_progress_forwarder(shared: &Arc<Shared>, token: Value) -> Option<events::AbortOnDrop> {
    if token.is_null() {
        return None;
    }
    let mut rx = events::subscribe();
    let out = shared.out.clone();
    Some(events::AbortOnDrop(tokio::spawn(async move {
        let mut n: u64 = 0;
        while let Ok(ev) = rx.recv().await {
            let msg = match ev {
                AgentEvent::ToolStart { agent, title, .. } => format!("@{} · {}", agent, title),
                AgentEvent::SubagentDone { agent, status, steps } => format!("@{} terminó: {} ({} pasos)", agent, status, steps),
                AgentEvent::Notice { text, .. } => text,
                _ => continue,
            };
            n += 1;
            let _ = out.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": { "progressToken": token, "progress": n, "message": msg }
            }));
        }
    })))
}

/// `(is_error, texto)`: las tools devuelven texto; los errores empiezan con `[ERROR`.
fn tool_result(text: String) -> (bool, String) {
    (text.trim_start().starts_with("[ERROR"), text)
}

async fn handle_tool_call(shared: &Arc<Shared>, tool: &str, args: &Value, progress: Value) -> (bool, String) {
    let ws = shared.workspace.as_path();
    let cfg = &shared.config;
    match tool {
        "oai_delegate_subagent" | "lh_delegate_subagent" => {
            let agent = args["agent_name"].as_str().unwrap_or("");
            let task = args["task_brief"].as_str().unwrap_or("");
            if agent.is_empty() || task.trim().is_empty() {
                return (true, "Requiere `agent_name` y `task_brief`.".into());
            }
            let hints = args["context_hints"].as_str();
            let _guard = RUN_LOCK.lock().await;
            let fwd = spawn_progress_forwarder(shared, progress);
            let res = run_disposable_subagent(&shared.client, cfg, ws, agent, task, hints).await;
            drop(fwd);
            match res {
                Ok(rep) => (!rep.is_progress(), rep.to_compact_prompt_block()),
                Err(e) => (true, format!("Error en subagente `{}`: {:#}", agent, e)),
            }
        }
        "oai_run_ti_manager" | "lh_run_ti_manager" => {
            let goal = args["goal"].as_str().unwrap_or("");
            if goal.trim().is_empty() {
                return (true, "Requiere `goal`.".into());
            }
            let _guard = RUN_LOCK.lock().await;
            let fwd = spawn_progress_forwarder(shared, progress);
            let res = run_orchestrator(&shared.client, cfg, ws, goal).await;
            drop(fwd);
            match res {
                Ok(sum) => (!sum.completed, sum.final_response),
                Err(e) => (true, format!("Error en TI Manager: {:#}", e)),
            }
        }
        "oai_rollback" => {
            let _guard = RUN_LOCK.lock().await;
            let msg = checkpoint::rollback(ws, args["checkpoint"].as_str()).await;
            (!msg.starts_with("[OK]"), msg)
        }
        "oai_vision_inspect" | "lh_vision_inspect" => {
            let extra = cfg.extra_read_dirs();
            let fallback_model = cfg.agents.get("frontend_inspector").map(|a| a.model.as_str());
            tool_result(tool_vision_inspect(args, ws, &cfg.server, &cfg.vision, fallback_model, Some(&extra)).await)
        }
        "oai_web_rag" | "lh_web_rag" => tool_result(tool_web_rag(args, &cfg.permissions.allowed_private_hosts, &cfg.web, &cfg.vision.browser_path).await),
        "oai_catalog" | "lh_catalog" => {
            let mut out = String::from("Agentes:\n");
            let mut names: Vec<&String> = cfg.agents.keys().collect();
            names.sort();
            for n in names {
                let a = &cfg.agents[n];
                out.push_str(&format!("- `{}` ({}) → `{}`\n", n, a.role, a.model));
            }
            out.push('\n');
            out.push_str(&format_skills_catalog(ws));
            (false, out)
        }
        _ => (true, format!("Herramienta MCP desconocida: `{}`", tool)),
    }
}
