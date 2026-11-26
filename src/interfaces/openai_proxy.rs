//! Proxy agéntico OpenAI-compatible (`oai serve`): expone `oai-ti-manager` y cada subagente
//! como "modelos" para Continue, codecompanion, OpenWebUI, etc.
//!
//! Seguridad: token Bearer obligatorio fuera de loopback, sin CORS por defecto, validación de
//! `Host` (anti DNS-rebinding) y de `Origin` (anti drive-by desde el navegador), body acotado.

use crate::config::HarnessConfig;
use crate::core::client::LlamaClient;
use crate::core::events::{self, AbortOnDrop, AgentEvent};
use crate::core::orchestrator::run_orchestrator;
use crate::core::subagent::run_disposable_subagent;
use crate::core::RUN_LOCK;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

struct ProxyState {
    config: HarnessConfig,
    workspace: PathBuf,
    client: LlamaClient,
    token: Option<String>,
    allowed_origins: Vec<String>,
    allowed_hosts: Vec<String>,
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

pub async fn run_openai_proxy_server(config: &HarnessConfig, workspace: &Path, host: &str, port: u16) -> Result<()> {
    let token = std::env::var("OPENED_AI_SERVE_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .or_else(|| config.serve.api_token.clone().filter(|t| !t.trim().is_empty()));
    if !is_loopback_host(host) && token.is_none() {
        anyhow::bail!(
            "Escuchar en `{}` expone ejecución de comandos a la red. Define `serve.api_token` en la config u `OPENED_AI_SERVE_TOKEN`.",
            host
        );
    }

    let addr = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&addr).await?;
    let mut allowed_hosts = vec!["127.0.0.1".to_string(), "localhost".to_string(), "[::1]".to_string()];
    if !is_loopback_host(host) && host != "0.0.0.0" {
        allowed_hosts.push(host.to_string());
    }
    eprintln!("🌐 Opened-AI proxy OpenAI-compatible en http://{}/v1 (workspace: {})", addr, workspace.display());
    eprintln!(
        "   Auth: {} · Modelos: {}",
        if token.is_some() { "Bearer token requerido" } else { "sin token (solo loopback)" },
        {
            let mut n: Vec<String> = config.agents.keys().map(|k| format!("oai-{}", k.replace('_', "-"))).collect();
            n.sort();
            n.join(", ")
        }
    );

    let state = Arc::new(ProxyState {
        config: config.clone(),
        workspace: workspace.to_path_buf(),
        client: LlamaClient::new(config.server.clone())?,
        token,
        allowed_origins: config.serve.allowed_origins.clone(),
        // Con 0.0.0.0 cualquier IP local es válida como Host si hay token
        allowed_hosts,
    });

    loop {
        let (stream, _) = listener.accept().await?;
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle_http_connection(stream, &st).await {
                eprintln!("[WARN proxy]: {}", e);
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Lee una petición HTTP/1.1 completa respetando `Content-Length` (antes un solo `read()`
/// truncaba cuerpos partidos en varios paquetes TCP).
async fn read_request(stream: &mut TcpStream) -> Result<Option<Request>> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            anyhow::bail!("cabeceras demasiado grandes");
        }
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut tmp)).await??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect();
    let content_length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        anyhow::bail!("body demasiado grande ({} bytes)", content_length);
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut tmp)).await??;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Ok(Some(Request { method, path, headers, body }))
}

fn cors_headers(st: &ProxyState, req: &Request) -> String {
    match req.header("origin") {
        Some(o) if st.allowed_origins.iter().any(|a| a == o) => format!(
            "Access-Control-Allow-Origin: {}\r\nVary: Origin\r\nAccess-Control-Allow-Headers: Authorization, Content-Type\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\n",
            o
        ),
        _ => String::new(),
    }
}

async fn send(stream: &mut TcpStream, status: u16, extra_headers: &str, body: &str) -> Result<()> {
    let text = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        text,
        extra_headers,
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

fn err_body(msg: &str) -> String {
    json!({ "error": { "message": msg, "type": "invalid_request_error" } }).to_string()
}

async fn handle_http_connection(mut stream: TcpStream, st: &ProxyState) -> Result<()> {
    let Some(req) = read_request(&mut stream).await? else {
        return Ok(());
    };
    let cors = cors_headers(st, &req);

    // Anti DNS-rebinding: el Host debe ser loopback/configurado (o cualquiera si hay token)
    let host_hdr = req.header("host").unwrap_or("").to_lowercase();
    let host_only = host_hdr.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or(host_hdr.clone());
    if st.token.is_none() && !st.allowed_hosts.contains(&host_only) {
        return send(&mut stream, 403, &cors, &err_body("Host no permitido")).await;
    }
    // Anti drive-by: un navegador siempre envía Origin en peticiones cross-site
    if let Some(origin) = req.header("origin") {
        if !st.allowed_origins.iter().any(|a| a == origin) {
            return send(&mut stream, 403, "", &err_body("Origin no permitido")).await;
        }
    }
    if req.method == "OPTIONS" {
        return send(&mut stream, 204, &cors, "").await;
    }
    if let Some(tok) = &st.token {
        let ok = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|v| v.trim() == tok.trim())
            .unwrap_or(false);
        if !ok {
            return send(&mut stream, 401, &cors, &err_body("Token Bearer inválido o ausente")).await;
        }
    }

    let path = req.path.split('?').next().unwrap_or("");
    if req.method == "GET" && (path == "/v1/models" || path == "/models") {
        let mut names: Vec<&String> = st.config.agents.keys().collect();
        names.sort();
        let data: Vec<Value> = names
            .iter()
            .map(|n| json!({ "id": format!("oai-{}", n.replace('_', "-")), "object": "model", "owned_by": "opened-ai" }))
            .collect();
        return send(&mut stream, 200, &cors, &json!({ "object": "list", "data": data }).to_string()).await;
    }

    if req.method == "POST" && (path == "/v1/chat/completions" || path == "/chat/completions") {
        if !req
            .header("content-type")
            .map(|c| c.to_lowercase().contains("application/json"))
            .unwrap_or(false)
        {
            return send(&mut stream, 400, &cors, &err_body("Content-Type debe ser application/json")).await;
        }
        let payload: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return send(&mut stream, 400, &cors, &err_body(&format!("JSON inválido: {}", e))).await,
        };
        return handle_chat(&mut stream, st, &cors, payload).await;
    }

    send(&mut stream, 404, &cors, &err_body("Endpoint no encontrado")).await
}

fn msg_text(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Último mensaje de usuario + un resumen acotado de los turnos previos que el cliente reenvía.
fn build_goal(messages: &[Value]) -> String {
    let last_user_idx = messages.iter().rposition(|m| m["role"] == "user");
    let Some(idx) = last_user_idx else { return String::new() };
    let current = msg_text(&messages[idx]);
    let mut history = String::new();
    let mut prev: Vec<&Value> = messages[..idx]
        .iter()
        .rev()
        .filter(|m| m["role"] == "user" || m["role"] == "assistant")
        .take(6)
        .collect();
    prev.reverse();
    for m in prev {
        let t: String = msg_text(m).chars().take(600).collect();
        history.push_str(&format!("[{}]: {}\n", m["role"].as_str().unwrap_or(""), t));
    }
    if history.is_empty() {
        current
    } else {
        format!("Contexto de la conversación previa (resumido):\n{}\nPetición actual:\n{}", history, current)
    }
}

async fn handle_chat(stream: &mut TcpStream, st: &ProxyState, cors: &str, payload: Value) -> Result<()> {
    let requested_model = payload["model"].as_str().unwrap_or("oai-ti-manager").to_string();
    let is_stream = payload["stream"].as_bool().unwrap_or(false);
    let messages = payload["messages"].as_array().cloned().unwrap_or_default();
    let goal = build_goal(&messages);
    if goal.trim().is_empty() {
        return send(stream, 400, cors, &err_body("No hay mensaje de usuario")).await;
    }
    // `/v1/models` publica `oai-<agente>` con `_`→`-`: se resuelve contra los nombres reales
    // para que agentes cuyo nombre ya lleva `-` también funcionen.
    let wanted = requested_model.trim_start_matches("oai-").trim_start_matches("lh-");
    let agent = st
        .config
        .agents
        .keys()
        .find(|k| k.as_str() == wanted || k.replace('_', "-") == wanted)
        .cloned()
        .unwrap_or_else(|| wanted.replace('-', "_"));
    if !st.config.agents.contains_key(&agent) {
        return send(stream, 404, cors, &err_body(&format!("Modelo `{}` no existe (GET /v1/models)", requested_model))).await;
    }

    let created = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let chat_id = format!("chatcmpl-oai-{}", created);

    // SSE: cabeceras ya, progreso como `reasoning_content` mientras corre el agente
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let _fwd = if is_stream {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n{}Connection: close\r\n\r\n",
            cors
        );
        stream.write_all(header.as_bytes()).await?;
        let mut ev_rx = events::subscribe();
        let tx2 = tx.clone();
        Some(AbortOnDrop(tokio::spawn(async move {
            while let Ok(ev) = ev_rx.recv().await {
                let line = match ev {
                    AgentEvent::ToolStart { agent, title, .. } => format!("· @{} {}\n", agent, title),
                    AgentEvent::SubagentDone { agent, status, .. } => format!("· @{} → {}\n", agent, status),
                    _ => continue,
                };
                let _ = tx2.send(line);
            }
        })))
    } else {
        None
    };

    let run = async {
        let _guard = RUN_LOCK.lock().await;
        if agent == "ti_manager" {
            match run_orchestrator(&st.client, &st.config, &st.workspace, &goal).await {
                Ok(s) => s.final_response,
                Err(e) => format!("Error ejecutando TI Manager: {:#}", e),
            }
        } else {
            match run_disposable_subagent(&st.client, &st.config, &st.workspace, &agent, &goal, None).await {
                Ok(r) => r.to_compact_prompt_block(),
                Err(e) => format!("Error ejecutando subagente `{}`: {:#}", agent, e),
            }
        }
    };
    tokio::pin!(run);

    let reply = if is_stream {
        loop {
            tokio::select! {
                r = &mut run => break r,
                Some(line) = rx.recv() => {
                    let chunk = json!({
                        "id": chat_id, "object": "chat.completion.chunk", "created": created, "model": requested_model,
                        "choices": [{ "index": 0, "delta": { "reasoning_content": line }, "finish_reason": null }]
                    });
                    if stream.write_all(format!("data: {}\n\n", chunk).as_bytes()).await.is_err() {
                        // El cliente se desconectó: abortar la corrida (drop del future)
                        return Ok(());
                    }
                }
            }
        }
    } else {
        run.await
    };

    if is_stream {
        let content = json!({
            "id": chat_id, "object": "chat.completion.chunk", "created": created, "model": requested_model,
            "choices": [{ "index": 0, "delta": { "role": "assistant", "content": reply }, "finish_reason": null }]
        });
        let done = json!({
            "id": chat_id, "object": "chat.completion.chunk", "created": created, "model": requested_model,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        });
        stream
            .write_all(format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", content, done).as_bytes())
            .await?;
        stream.flush().await?;
        Ok(())
    } else {
        let body = json!({
            "id": chat_id, "object": "chat.completion", "created": created, "model": requested_model,
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": reply }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
        });
        send(stream, 200, cors, &body.to_string()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_includes_bounded_history() {
        let msgs = vec![
            json!({"role":"system","content":"x"}),
            json!({"role":"user","content":"crea la API"}),
            json!({"role":"assistant","content":"hecho"}),
            json!({"role":"user","content":[{"type":"text","text":"ahora los tests"}]}),
        ];
        let g = build_goal(&msgs);
        assert!(g.contains("ahora los tests"));
        assert!(g.contains("[user]: crea la API"));
        assert!(!g.contains("[system]"));
    }
}
