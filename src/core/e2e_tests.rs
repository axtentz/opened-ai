//! Tests end-to-end con un servidor OpenAI-compatible simulado (SSE real sobre TCP):
//! validan los bucles agénticos completos sin necesitar llama.cpp.

use crate::config::HarnessConfig;
use crate::core::client::LlamaClient;
use crate::core::orchestrator::run_orchestrator;
use crate::core::subagent::run_disposable_subagent;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

enum Reply {
    Sse(String),
    Status(u16),
}

struct Mock {
    script: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<Value>>,
    /// Peticiones que no son `/chat/completions`: (línea de petición, body).
    other: Mutex<Vec<(String, Value)>>,
}

fn sse_tool_call(name: &str, args: Value) -> Reply {
    let a = serde_json::to_string(&args.to_string()).unwrap();
    Reply::Sse(format!(
        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"name\":\"{}\",\"arguments\":{}}}}}]}}}}]}}\n\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":12}}}}\n\n\
         data: [DONE]\n\n",
        name, a
    ))
}

fn sse_text(text: &str) -> Reply {
    let t = serde_json::to_string(text).unwrap();
    Reply::Sse(format!(
        "data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":\"pensando\"}}}}]}}\n\n\
         data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":150,\"completion_tokens\":20}}}}\n\n\
         data: [DONE]\n\n",
        t
    ))
}

async fn start_mock(script: Vec<Reply>) -> (String, Arc<Mock>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = Arc::new(Mock {
        script: Mutex::new(script.into_iter().collect()),
        requests: Mutex::new(Vec::new()),
        other: Mutex::new(Vec::new()),
    });
    let m = Arc::clone(&mock);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let m = Arc::clone(&m);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head_end, clen) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                        let clen = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        break (p, clen);
                    }
                };
                while buf.len() < head_end + 4 + clen {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let first_line = String::from_utf8_lossy(&buf[..head_end]).lines().next().unwrap_or("").to_string();
                let body: Value = serde_json::from_slice(&buf[head_end + 4..head_end + 4 + clen]).unwrap_or(Value::Null);
                if !first_line.contains("/chat/completions") {
                    m.other.lock().unwrap().push((first_line.clone(), body.clone()));
                    // Imita el Router Mode de llama-server: `/slots` exige `model` en el body y
                    // `/props?model=` responde con el `n_ctx` del proceso hijo.
                    let (code, payload) = if first_line.starts_with("POST /slots/") {
                        if body["model"].is_string() { (200, "{}".to_string()) } else { (400, "{}".to_string()) }
                    } else if first_line.starts_with("GET /props?model=") {
                        (200, r#"{"default_generation_settings":{"n_ctx":8192}}"#.to_string())
                    } else {
                        (404, String::new())
                    };
                    let resp = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        code,
                        payload.len(),
                        payload
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                m.requests.lock().unwrap().push(body);
                let reply = m.script.lock().unwrap().pop_front().unwrap_or_else(|| sse_text("(sin guion)"));
                let resp = match reply {
                    Reply::Sse(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        b.len(),
                        b
                    ),
                    Reply::Status(code) => format!(
                        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
                        code
                    ),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{}/v1", addr), mock)
}

fn config(base_url: &str, extra_agents: &str) -> HarnessConfig {
    let yaml = format!(
        "server:\n  base_url: \"{}\"\n  enable_slot_caching: false\n  max_retries: 3\ncontext_budget:\n  trace: false\n  auto_git_checkpoint: false\nagents:\n  ti_manager:\n    model: mgr\n    max_iterations: 6\n    allowed_tools: [delegate_subagent, update_plan, read_file]\n    system_prompt: \"Eres el manager.\"\n{}",
        base_url, extra_agents
    );
    serde_yaml::from_str(&yaml).unwrap()
}

fn tmp_ws(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "oai_e2e_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

const EXPLORER: &str = "  explorer:\n    model: sub\n    max_iterations: 4\n    allowed_tools: [read_file]\n    system_prompt: \"Explora.\"\n";

#[tokio::test]
async fn subagent_runs_tool_and_returns_report() {
    let (url, mock) = start_mock(vec![
        sse_tool_call("read_file", json!({ "path": "a.txt" })),
        sse_text("Listo: a.txt contiene hola"),
    ])
    .await;
    let ws = tmp_ws("sub");
    std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();

    let rep = run_disposable_subagent(&client, &cfg, &ws, "explorer", "lee a.txt", None).await.unwrap();
    assert_eq!(rep.status, "COMPLETED");
    assert!(rep.summary_deliverable.contains("Listo"));

    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let msgs = reqs[1]["messages"].as_array().unwrap();
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool result enviado");
    assert!(tool_msg["content"].as_str().unwrap().contains("hola"));
    // El id de la tool call (omitido por el servidor) fue generado y emparejado
    let call_id = msgs.iter().find(|m| m["role"] == "assistant").unwrap()["tool_calls"][0]["id"].clone();
    assert_eq!(tool_msg["tool_call_id"], call_id);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn verify_gate_feeds_failure_back_and_reports_verify_failed() {
    let (url, mock) = start_mock(vec![
        sse_tool_call("apply_diff", json!({ "path": "a.txt", "search": "hola", "replace": "nuevo" })),
        sse_text("Cambié a.txt"),
        sse_text("Revisé de nuevo, sigue igual"),
    ])
    .await;
    let ws = tmp_ws("verify");
    std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
    let dev = "  dev:\n    model: sub\n    max_iterations: 6\n    allowed_tools: [apply_diff, read_file]\n    verify_command: \"git this-subcommand-does-not-exist\"\n";
    let cfg = config(&url, dev);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();

    let rep = run_disposable_subagent(&client, &cfg, &ws, "dev", "cambia hola por nuevo", None).await.unwrap();
    assert_eq!(rep.status, "VERIFY_FAILED", "{}", rep.summary_deliverable);
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "nuevo\n");
    // El error de verificación se devolvió al modelo antes de rendirse
    let reqs = mock.requests.lock().unwrap();
    let last_msgs = reqs[2]["messages"].as_array().unwrap();
    assert!(last_msgs
        .iter()
        .any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains("VERIFICACIÓN FALLÓ")));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn verify_gate_passes_with_successful_command() {
    let (url, _mock) = start_mock(vec![
        sse_tool_call("apply_diff", json!({ "path": "a.txt", "search": "hola", "replace": "nuevo" })),
        sse_text("Cambié a.txt"),
    ])
    .await;
    let ws = tmp_ws("verify_ok");
    std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
    let dev = "  dev:\n    model: sub\n    max_iterations: 6\n    allowed_tools: [apply_diff]\n    verify_command: \"git --version\"\n";
    let cfg = config(&url, dev);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "dev", "cambia hola", None).await.unwrap();
    assert_eq!(rep.status, "COMPLETED_VERIFIED");
    assert!(rep.is_progress());
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn orchestrator_delegates_and_finishes() {
    let (url, mock) = start_mock(vec![
        sse_tool_call("delegate_subagent", json!({ "agent_name": "explorer", "task_brief": "resume a.txt" })),
        sse_text("exploré: dice hola"),
        sse_text("Terminado: el archivo saluda."),
    ])
    .await;
    let ws = tmp_ws("orch");
    std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();

    let sum = run_orchestrator(&client, &cfg, &ws, "¿qué dice a.txt?").await.unwrap();
    assert_eq!(sum.subagents_invoked, 1);
    assert!(sum.final_response.contains("Terminado"));
    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs[0]["model"], "mgr");
    assert_eq!(reqs[1]["model"], "sub");
    // El manager recibió el reporte compacto, no el historial del subagente
    let mgr_msgs = reqs[2]["messages"].as_array().unwrap();
    let report = mgr_msgs.iter().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(report.contains("[REPORTE SUBAGENTE `explorer`") && report.contains("Estado: COMPLETED"), "{}", report);
    assert!(!mgr_msgs.iter().any(|m| m["content"].as_str().unwrap_or("").contains("Explora.")));
    // La sesión quedó persistida
    assert!(ws.join(".harness/manager_session.json").exists());
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn transient_errors_are_retried() {
    let (url, mock) = start_mock(vec![Reply::Status(503), sse_text("ok tras reintento")]).await;
    let ws = tmp_ws("retry");
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "explorer", "di ok", None).await.unwrap();
    assert!(rep.summary_deliverable.contains("ok tras reintento"));
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn disallowed_tool_from_model_is_refused_inside_loop() {
    let (url, _mock) = start_mock(vec![
        sse_tool_call("shell_exec", json!({ "command": "echo pwned > pwned.txt" })),
        sse_text("No pude ejecutar shell"),
    ])
    .await;
    let ws = tmp_ws("deny");
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "explorer", "intenta shell", None).await.unwrap();
    assert!(!ws.join("pwned.txt").exists());
    assert_eq!(rep.status, "COMPLETED");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn malformed_text_tool_call_is_retried_not_taken_as_final() {
    // Un modelo pequeño emite la tool call en texto con el JSON truncado; el bucle debe pedir
    // reintento en vez de cerrar el subagente con ese texto como "respuesta final".
    let (url, mock) = start_mock(vec![
        sse_text(r#"<tool_call>{"name":"read_file","arguments":{"path":"a.txt"#),
        sse_tool_call("read_file", json!({ "path": "a.txt" })),
        sse_text("Listo: a.txt contiene hola"),
    ])
    .await;
    let ws = tmp_ws("malformed");
    std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();

    let rep = run_disposable_subagent(&client, &cfg, &ws, "explorer", "lee a.txt", None).await.unwrap();
    assert_eq!(rep.status, "COMPLETED");
    assert!(rep.summary_deliverable.contains("Listo"));
    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let second = serde_json::to_string(&reqs[1]["messages"]).unwrap();
    assert!(second.contains("ERROR FORMATO DE HERRAMIENTA"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn router_mode_slots_send_model_and_props_query_reads_n_ctx() {
    let (url, mock) = start_mock(vec![]).await;
    let mut cfg = config(&url, EXPLORER);
    cfg.server.enable_slot_caching = true;
    cfg.server.slots_url = format!("{}/slots", url.trim_end_matches("/v1"));
    let client = LlamaClient::new(cfg.server.clone()).unwrap();

    // `/upstream/...` (llama-swap) da 404 → cae a `/slots/0` con `model` en el body → 200
    assert!(client.save_slot("mgr", 0, "m.bin").await.is_done());
    assert!(client.restore_slot("mgr", 0, "m.bin").await.is_done());
    // `n_ctx` del proceso hijo vía `/props?model=`
    assert_eq!(client.model_context_size("mgr").await, Some(8192));

    let other = mock.other.lock().unwrap();
    let slot_req = other.iter().find(|(l, _)| l.starts_with("POST /slots/0?action=save")).expect("POST /slots");
    assert_eq!(slot_req.1["model"], "mgr");
    assert_eq!(slot_req.1["filename"], "m.bin");
}

#[tokio::test]
async fn slot_failure_is_reported_not_silent() {
    let (url, _mock) = start_mock(vec![]).await;
    let mut cfg = config(&url, EXPLORER);
    cfg.server.enable_slot_caching = true;
    // Ruta que el mock no conoce → 404 en ambos intentos
    cfg.server.slots_url = format!("{}/no-slots", url.trim_end_matches("/v1"));
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    match client.save_slot("mgr", 0, "m.bin").await {
        crate::core::client::SlotOutcome::Failed(why) => assert!(why.contains("404")),
        other => panic!("esperaba Failed, obtuve {:?}", other),
    }
    cfg.server.enable_slot_caching = false;
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    assert_eq!(client.save_slot("mgr", 0, "m.bin").await, crate::core::client::SlotOutcome::Skipped);
}
