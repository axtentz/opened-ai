//! Servidor ACP (Agent Client Protocol v1, JSON-RPC 2.0 sobre stdio) para Zed,
//! Neovim (`codecompanion.nvim`, `avante.nvim`) y otros clientes ACP.
//!
//! - `initialize`, `authenticate`, `session/new`, `session/load`, `session/set_mode`,
//!   `session/prompt`, notificación `session/cancel`.
//! - Progreso en vivo vía `session/update`: `agent_thought_chunk`, `tool_call`,
//!   `tool_call_update`, `plan`, `agent_message_chunk`.
//! - Acciones sensibles → `session/request_permission` al cliente (el usuario aprueba en su IDE).
//! - Modos = agentes: `ti_manager` (orquestador) o cualquier subagente directo.

use crate::config::HarnessConfig;
use crate::core::client::LlamaClient;
use crate::core::events::{self, AgentEvent};
use crate::core::orchestrator::{run_orchestrator_with_session, OrchestratorSession};
use crate::core::sandbox::{self, Approval, ApprovalRequest};
use crate::core::subagent::run_disposable_subagent;
use crate::core::RUN_LOCK;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

const PROTOCOL_VERSION: u64 = 1;

struct SessionState {
    workspace: PathBuf,
    orch: Option<OrchestratorSession>,
    mode: String,
    /// (abort de la tarea, id JSON-RPC del `session/prompt` en curso)
    running: Option<(tokio::task::AbortHandle, Value)>,
}

struct Acp {
    config: HarnessConfig,
    client: LlamaClient,
    out: mpsc::UnboundedSender<Value>,
    sessions: Mutex<HashMap<String, SessionState>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    next_id: AtomicU64,
    active_session: Mutex<Option<String>>,
}

impl Acp {
    fn send(&self, v: Value) {
        let _ = self.out.send(v);
    }
    fn reply(&self, id: Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }
    fn reply_err(&self, id: Value, code: i64, msg: impl Into<String>) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg.into() } }));
    }
    fn update(&self, session_id: &str, update: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": session_id, "update": update }
        }));
    }
    fn text_chunk(&self, session_id: &str, kind: &str, text: &str) {
        self.update(
            session_id,
            json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } }),
        );
    }

    /// Petición agente → cliente con espera de respuesta.
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Option<Value> {
        let id = format!("oai-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        if let Ok(mut p) = self.pending.lock() {
            p.insert(id.clone(), tx);
        }
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let res = tokio::time::timeout(timeout, rx).await.ok().and_then(|r| r.ok());
        if let Ok(mut p) = self.pending.lock() {
            p.remove(&id);
        }
        res
    }

    fn modes(&self, current: &str) -> Value {
        let mut names: Vec<&String> = self.config.agents.keys().collect();
        names.sort_by_key(|n| (*n != "ti_manager", (*n).clone()));
        let available: Vec<Value> = names
            .iter()
            .map(|n| {
                let a = &self.config.agents[*n];
                json!({
                    "id": n,
                    "name": if *n == "ti_manager" { "TI Manager (orquestador)".to_string() } else { format!("@{}", n) },
                    "description": format!("{} · {}", a.role, a.model)
                })
            })
            .collect();
        json!({ "currentModeId": current, "availableModes": available })
    }
}

pub async fn run_acp_stdio_server(config: &HarnessConfig, workspace: &Path) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let acp = Arc::new(Acp {
        config: config.clone(),
        client: LlamaClient::new(config.server.clone())?,
        out: tx,
        sessions: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        active_session: Mutex::new(None),
    });
    let default_ws = workspace.to_path_buf();

    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = rx.recv().await {
            if stdout.write_all(format!("{}\n", msg).as_bytes()).await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
    });

    install_permission_bridge(&acp);

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                acp.send(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("Parse error: {}", e) } }));
                continue;
            }
        };
        handle(&acp, msg, &default_ws);
    }

    sandbox::set_approver(None);
    drop(acp);
    let _ = writer.await;
    Ok(())
}

/// Las aprobaciones del sandbox se resuelven en el IDE con `session/request_permission`.
fn install_permission_bridge(acp: &Arc<Acp>) {
    let weak = Arc::downgrade(acp);
    sandbox::set_approver(Some(Arc::new(move |req: ApprovalRequest| {
        let weak = weak.clone();
        Box::pin(async move {
            let Some(acp) = weak.upgrade() else { return Approval::Deny };
            let Some(session_id) = acp.active_session.lock().ok().and_then(|g| g.clone()) else {
                return Approval::Deny;
            };
            let kind = events::tool_kind(&req.tool);
            let params = json!({
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": format!("perm-{}", acp.next_id.fetch_add(1, Ordering::Relaxed)),
                    "title": format!("@{} · {}: {}", req.agent, req.tool, req.subject),
                    "kind": kind,
                    "status": "pending",
                    "rawInput": { "tool": req.tool, "subject": req.subject, "reason": req.reason }
                },
                "options": [
                    { "optionId": "allow", "name": "Permitir", "kind": "allow_once" },
                    { "optionId": "allow_always", "name": "Permitir siempre", "kind": "allow_always" },
                    { "optionId": "reject", "name": "Rechazar", "kind": "reject_once" }
                ]
            });
            match acp.request("session/request_permission", params, Duration::from_secs(600)).await {
                Some(res) => match res["outcome"]["optionId"].as_str() {
                    Some("allow") if res["outcome"]["outcome"] == "selected" => Approval::Allow,
                    Some("allow_always") if res["outcome"]["outcome"] == "selected" => Approval::AllowAlways,
                    _ => Approval::Deny,
                },
                None => Approval::Deny,
            }
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = Approval> + Send>>
    })));
}

fn handle(acp: &Arc<Acp>, msg: Value, default_ws: &Path) {
    // Respuesta del cliente a una petición nuestra
    if msg.get("method").is_none() {
        if let Some(id) = msg["id"].as_str() {
            let tx = acp.pending.lock().ok().and_then(|mut p| p.remove(id));
            if let Some(tx) = tx {
                let _ = tx.send(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        return;
    }

    let method = msg["method"].as_str().unwrap_or("").to_string();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    let id = msg.get("id").cloned();

    match (method.as_str(), id) {
        ("session/cancel", _) => {
            let sid = params["sessionId"].as_str().unwrap_or("").to_string();
            let running = acp
                .sessions
                .lock()
                .ok()
                .and_then(|mut s| s.get_mut(&sid).and_then(|st| st.running.take()));
            if let Some((abort, req_id)) = running {
                abort.abort();
                acp.reply(req_id, json!({ "stopReason": "cancelled" }));
            }
        }
        (_, None) => {} // otras notificaciones: ignorar
        ("initialize", Some(id)) => acp.reply(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": { "image": false, "audio": false, "embeddedContext": true }
                },
                "authMethods": [],
                "agentInfo": { "name": "opened-ai", "title": "Opened-AI", "version": env!("CARGO_PKG_VERSION") }
            }),
        ),
        ("authenticate", Some(id)) => acp.reply(id, json!({})),
        ("session/new", Some(id)) => {
            let ws = params["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| default_ws.to_path_buf());
            let sid = format!("oai-{}", acp.next_id.fetch_add(1, Ordering::Relaxed));
            if let Ok(mut s) = acp.sessions.lock() {
                s.insert(
                    sid.clone(),
                    SessionState {
                        orch: Some(OrchestratorSession::new(&acp.config, &ws)),
                        workspace: ws,
                        mode: "ti_manager".into(),
                        running: None,
                    },
                );
            }
            acp.reply(id, json!({ "sessionId": sid, "modes": acp.modes("ti_manager") }));
        }
        ("session/load", Some(id)) => {
            let sid = params["sessionId"].as_str().unwrap_or("").to_string();
            let ws = params["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| default_ws.to_path_buf());
            let Some(saved) = OrchestratorSession::load_saved(&ws) else {
                acp.reply_err(id, -32002, "No hay sesión guardada en .harness/manager_session.json");
                return;
            };
            // Re-emitir el historial visible al cliente
            for m in &saved.messages {
                let Some(text) = m.content.as_deref().filter(|t| !t.trim().is_empty()) else { continue };
                match m.role.as_str() {
                    "user" if !text.starts_with('[') => acp.text_chunk(&sid, "user_message_chunk", text),
                    "assistant" if m.tool_calls.is_none() => acp.text_chunk(&sid, "agent_message_chunk", text),
                    _ => {}
                }
            }
            if let Ok(mut s) = acp.sessions.lock() {
                s.insert(
                    sid.clone(),
                    SessionState { workspace: ws, orch: Some(saved), mode: "ti_manager".into(), running: None },
                );
            }
            acp.reply(id, json!({ "modes": acp.modes("ti_manager") }));
        }
        ("session/set_mode", Some(id)) => {
            let sid = params["sessionId"].as_str().unwrap_or("");
            let mode = params["modeId"].as_str().unwrap_or("");
            if !acp.config.agents.contains_key(mode) {
                acp.reply_err(id, -32602, format!("Modo desconocido `{}`", mode));
                return;
            }
            let ok = acp
                .sessions
                .lock()
                .ok()
                .and_then(|mut s| s.get_mut(sid).map(|st| st.mode = mode.to_string()))
                .is_some();
            if ok {
                acp.reply(id, json!({}));
                acp.update(sid, json!({ "sessionUpdate": "current_mode_update", "currentModeId": mode }));
            } else {
                acp.reply_err(id, -32602, "Sesión desconocida");
            }
        }
        ("session/prompt", Some(id)) => start_prompt(acp, id, params),
        (_, Some(id)) => acp.reply_err(id, -32601, format!("Método ACP no soportado: {}", method)),
    }
}

/// Convierte los `ContentBlock` del prompt a texto (texto, enlaces y recursos embebidos).
fn prompt_to_text(prompt: &Value) -> String {
    if let Some(s) = prompt.as_str() {
        return s.to_string();
    }
    let mut out = String::new();
    for block in prompt.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                out.push_str(block["text"].as_str().unwrap_or(""));
                out.push('\n');
            }
            Some("resource_link") => {
                out.push_str(&format!("[archivo referenciado: {}]\n", block["uri"].as_str().unwrap_or("")));
            }
            Some("resource") => {
                let r = &block["resource"];
                if let Some(text) = r["text"].as_str() {
                    let clipped: String = text.chars().take(20_000).collect();
                    out.push_str(&format!(
                        "Contenido de {}:\n```\n{}\n```\n",
                        r["uri"].as_str().unwrap_or("recurso"),
                        clipped
                    ));
                }
            }
            _ => {}
        }
    }
    out.trim().to_string()
}

fn start_prompt(acp: &Arc<Acp>, id: Value, params: Value) {
    let sid = params["sessionId"].as_str().unwrap_or("").to_string();
    let text = prompt_to_text(&params["prompt"]);

    let taken = acp.sessions.lock().ok().and_then(|mut s| {
        let st = s.get_mut(&sid)?;
        if st.running.is_some() {
            return Some(Err(()));
        }
        Some(Ok((st.workspace.clone(), st.mode.clone(), st.orch.take())))
    });
    let (workspace, mode, orch) = match taken {
        None => return acp.reply_err(id, -32602, "Sesión desconocida (usa session/new)"),
        Some(Err(())) => return acp.reply_err(id, -32000, "Ya hay un prompt en curso en esta sesión"),
        Some(Ok(v)) => v,
    };
    if text.is_empty() {
        if let Ok(mut s) = acp.sessions.lock() {
            if let Some(st) = s.get_mut(&sid) {
                st.orch = orch;
            }
        }
        return acp.reply(id, json!({ "stopReason": "end_turn" }));
    }

    let acp2 = Arc::clone(acp);
    let sid2 = sid.clone();
    let id2 = id.clone();
    let task = tokio::spawn(async move {
        let _guard = RUN_LOCK.lock().await;
        if let Ok(mut a) = acp2.active_session.lock() {
            *a = Some(sid2.clone());
        }
        // Si la tarea se aborta (session/cancel), el forwarder muere con ella
        let fwd = crate::core::events::AbortOnDrop(spawn_event_forwarder(&acp2, &sid2, &workspace));
        // Tras un cancel la sesión en memoria se perdió con la tarea: se recupera del disco
        let mut orch = orch
            .or_else(|| OrchestratorSession::load_saved(&workspace))
            .unwrap_or_else(|| OrchestratorSession::new(&acp2.config, &workspace));

        // `@agente tarea` fuerza un subagente puntual aunque el modo sea el orquestador
        let direct = text.strip_prefix('@').and_then(|rest| {
            let mut sp = rest.splitn(2, char::is_whitespace);
            match (sp.next(), sp.next()) {
                (Some(a), Some(t)) if acp2.config.agents.contains_key(a) => Some((a.to_string(), t.trim().to_string())),
                _ => None,
            }
        });
        let (agent, task_text) = match direct {
            Some(v) => v,
            None => (mode.clone(), text.clone()),
        };

        let (reply_text, stop) = if agent == "ti_manager" {
            match run_orchestrator_with_session(&mut orch, &acp2.client, &acp2.config, &workspace, &task_text).await {
                Ok(s) => (s.final_response, "end_turn"),
                Err(e) => (format!("❌ Error en TI Manager: {:#}", e), "end_turn"),
            }
        } else {
            match run_disposable_subagent(&acp2.client, &acp2.config, &workspace, &agent, &task_text, None).await {
                Ok(r) => (r.to_compact_prompt_block(), "end_turn"),
                Err(e) => (format!("❌ Error en @{}: {:#}", agent, e), "end_turn"),
            }
        };

        drop(fwd);
        acp2.text_chunk(&sid2, "agent_message_chunk", &reply_text);
        if let Ok(mut a) = acp2.active_session.lock() {
            *a = None;
        }
        let still_ours = acp2
            .sessions
            .lock()
            .ok()
            .and_then(|mut s| {
                let st = s.get_mut(&sid2)?;
                st.orch = Some(orch);
                st.running.take()
            })
            .is_some();
        if still_ours {
            acp2.reply(id2, json!({ "stopReason": stop }));
        }
    });

    if let Ok(mut s) = acp.sessions.lock() {
        if let Some(st) = s.get_mut(&sid) {
            st.running = Some((task.abort_handle(), id));
        }
    }
}

/// Traduce eventos del núcleo a `session/update`.
fn spawn_event_forwarder(acp: &Arc<Acp>, sid: &str, workspace: &Path) -> tokio::task::JoinHandle<()> {
    let mut rx = events::subscribe();
    let acp = Arc::clone(acp);
    let sid = sid.to_string();
    let ws = workspace.to_path_buf();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            match ev {
                AgentEvent::Thinking { agent, text } => {
                    let t: String = text.chars().take(4000).collect();
                    acp.text_chunk(&sid, "agent_thought_chunk", &format!("[{}] {}\n", agent, t));
                }
                AgentEvent::ToolStart { id, title, kind, path, .. } => {
                    let mut upd = json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "title": title,
                        "kind": kind,
                        "status": "in_progress"
                    });
                    if let Some(p) = path {
                        let abs = if Path::new(&p).is_absolute() { PathBuf::from(&p) } else { ws.join(&p) };
                        upd["locations"] = json!([{ "path": abs.display().to_string() }]);
                    }
                    acp.update(&sid, upd);
                }
                AgentEvent::ToolEnd { id, ok, preview, .. } => acp.update(
                    &sid,
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": if ok { "completed" } else { "failed" },
                        "content": [{ "type": "content", "content": { "type": "text", "text": preview } }]
                    }),
                ),
                AgentEvent::Plan { entries } => acp.update(
                    &sid,
                    json!({
                        "sessionUpdate": "plan",
                        "entries": entries.iter().map(|(c, done)| json!({
                            "content": c,
                            "priority": "medium",
                            "status": if *done { "completed" } else { "pending" }
                        })).collect::<Vec<_>>()
                    }),
                ),
                AgentEvent::SubagentDone { agent, status, steps } => {
                    acp.text_chunk(&sid, "agent_thought_chunk", &format!("@{} → {} ({} pasos)\n", agent, status, steps))
                }
                AgentEvent::Notice { text, .. } => acp.text_chunk(&sid, "agent_thought_chunk", &format!("{}\n", text)),
                AgentEvent::LlmCall { .. } | AgentEvent::Final { .. } => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_blocks_are_flattened() {
        let p = json!([
            { "type": "text", "text": "Arregla el bug" },
            { "type": "resource_link", "uri": "file:///p/src/main.rs", "name": "main.rs" },
            { "type": "resource", "resource": { "uri": "file:///p/a.rs", "text": "fn a() {}" } }
        ]);
        let t = prompt_to_text(&p);
        assert!(t.contains("Arregla el bug"));
        assert!(t.contains("file:///p/src/main.rs"));
        assert!(t.contains("fn a() {}"));
        assert_eq!(prompt_to_text(&json!("hola")), "hola");
    }
}
