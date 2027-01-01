//! Tests end-to-end con un servidor OpenAI-compatible simulado (SSE real sobre TCP):
//! validan los bucles agénticos completos sin necesitar llama.cpp.

use crate::core::runtime::NOTES_SYSTEM;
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
                // La consulta de apuntes no es un turno: se contesta aparte, sin gastar el guion
                let noting = body["messages"][0]["content"].as_str().is_some_and(|c| c.starts_with(NOTES_SYSTEM));
                let reply = if noting {
                    m.other.lock().unwrap().push(("APUNTES".into(), body));
                    sse_text("200")
                } else {
                    m.requests.lock().unwrap().push(body);
                    m.script.lock().unwrap().pop_front().unwrap_or_else(|| sse_text("(sin guion)"))
                };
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

fn task(agent: &str, brief: &str) -> crate::core::assignment::Assignment {
    crate::core::assignment::Assignment { agent: agent.into(), brief: brief.into(), ..Default::default() }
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

/// Tool call precedida de razonamiento en el campo `field` (o `<think>` en `content` si es "inline").
fn sse_think_call(field: &str, think: &str, name: &str, args: Value) -> Reply {
    let delta = if field == "inline" {
        json!({ "content": format!("<think>\n{}\n</think>\n\n", think) })
    } else {
        json!({ field: think })
    };
    let Reply::Sse(call) = sse_tool_call(name, args) else { unreachable!() };
    Reply::Sse(format!("data: {}\n\n{}", json!({ "choices": [{ "delta": delta }] }), call))
}

fn assistant_msgs(req: &Value) -> Vec<Value> {
    req["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").cloned().collect()
}

const WRITER: &str = "  dev:\n    model: sub\n    max_iterations: 8\n    allowed_tools: [read_file, write_file]\n";

#[tokio::test]
async fn reasoning_goes_back_in_the_format_each_server_uses() {
    for field in ["reasoning_content", "reasoning", "inline"] {
        let (url, mock) = start_mock(vec![
            sse_think_call(field, "PLAN-1", "read_file", json!({ "path": "a.txt" })),
            sse_text("Listo"),
        ])
        .await;
        let ws = tmp_ws("think");
        std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
        let cfg = config(&url, EXPLORER);
        let client = LlamaClient::new(cfg.server.clone()).unwrap();
        run_disposable_subagent(&client, &cfg, &ws, "explorer", "abre a.txt", None).await.unwrap();
        let reqs = mock.requests.lock().unwrap();
        let a = &assistant_msgs(&reqs[1])[0];
        let sent = if field == "inline" { &a["content"] } else { &a[field] };
        assert!(sent.as_str().unwrap_or("").contains("PLAN-1"), "{}: {}", field, a);
        assert_eq!(a.to_string().matches("PLAN-1").count(), 1, "{}", a);
        let _ = std::fs::remove_dir_all(&ws);
    }
}

#[tokio::test]
async fn models_without_reasoning_get_no_extra_field_and_flag_disables_it() {
    for (think, flag) in [(false, true), (true, false)] {
        let call = if think {
            sse_think_call("reasoning_content", "PLAN-1", "read_file", json!({ "path": "a.txt" }))
        } else {
            sse_tool_call("read_file", json!({ "path": "a.txt" }))
        };
        let (url, mock) = start_mock(vec![call, sse_text("Listo")]).await;
        let ws = tmp_ws("nothink");
        std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
        let mut cfg = config(&url, EXPLORER);
        cfg.context_budget.return_reasoning = flag;
        let client = LlamaClient::new(cfg.server.clone()).unwrap();
        run_disposable_subagent(&client, &cfg, &ws, "explorer", "abre a.txt", None).await.unwrap();
        let sent = mock.requests.lock().unwrap()[1]["messages"].to_string();
        assert!(!sent.contains("reasoning") && !sent.contains("PLAN-1"), "{}", sent);
        let _ = std::fs::remove_dir_all(&ws);
    }
}

#[tokio::test]
async fn server_that_rejects_reasoning_is_retried_without_it_and_remembered() {
    let read = |p: &str| sse_think_call("reasoning_content", "PLAN", "read_file", json!({ "path": p }));
    let (url, mock) = start_mock(vec![read("a.txt"), Reply::Status(400), read("b.txt"), sse_text("Listo")]).await;
    let ws = tmp_ws("reject");
    std::fs::write(ws.join("a.txt"), "a").unwrap();
    std::fs::write(ws.join("b.txt"), "b").unwrap();
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "explorer", "abre los dos", None).await.unwrap();
    assert_eq!(rep.status, "COMPLETED");
    let reqs = mock.requests.lock().unwrap();
    let has: Vec<bool> = reqs.iter().map(|r| r["messages"].to_string().contains("reasoning_content")).collect();
    assert_eq!(has, [false, true, false, false]);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn small_window_sheds_old_reasoning_before_tool_results() {
    let long = "x".repeat(9000);
    let mut script: Vec<Reply> = ["a", "b", "c"]
        .iter()
        .map(|p| sse_think_call("reasoning_content", &format!("PASO-{} {}", p, long), "read_file", json!({ "path": format!("{}.txt", p) })))
        .collect();
    script.push(sse_text("Listo"));
    let (url, mock) = start_mock(script).await;
    let ws = tmp_ws("small");
    for p in ["a", "b", "c"] {
        std::fs::write(ws.join(format!("{}.txt", p)), format!("DATO-{}", p)).unwrap();
    }
    let mut cfg = config(&url, EXPLORER);
    cfg.context_budget.max_context_tokens = 8192;
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_disposable_subagent(&client, &cfg, &ws, "explorer", "abre los tres", None).await.unwrap();
    let last = mock.requests.lock().unwrap()[3]["messages"].to_string();
    assert!(!last.contains("PASO-a") && last.contains("PASO-c"));
    assert!(["DATO-a", "DATO-b", "DATO-c"].iter().all(|d| last.contains(d)));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn past_turn_reasoning_is_kept_only_if_configured() {
    for strip in [true, false] {
        let (url, mock) = start_mock(vec![sse_text("uno"), sse_text("dos")]).await;
        let ws = tmp_ws("turns");
        let mut cfg = config(&url, EXPLORER);
        cfg.context_budget.strip_historical_thinking = strip;
        let client = LlamaClient::new(cfg.server.clone()).unwrap();
        let mut s = crate::core::orchestrator::OrchestratorSession::new(&cfg, &ws);
        for goal in ["hola", "sigue"] {
            crate::core::orchestrator::run_orchestrator_with_session(&mut s, &client, &cfg, &ws, goal).await.unwrap();
        }
        let sent = mock.requests.lock().unwrap()[1]["messages"].to_string();
        assert_eq!(sent.contains("pensando"), !strip);
        let _ = std::fs::remove_dir_all(&ws);
    }
}

/// Reproduce la tarea que salió mal: el README citado tiene otro nombre, el manager se salta al
/// explorador y el desarrollador intenta escribir de memoria.
#[tokio::test]
async fn page_about_the_project_cannot_be_written_before_reading_its_readme() {
    let page = |t: &str| json!({ "path": "web/index.html", "content": t });
    let (url, mock) = start_mock(vec![
        sse_tool_call("delegate_subagent", json!({ "agent_name": "dev", "task_brief": "Crea web/index.html con los comandos" })),
        sse_tool_call("write_file", page("INVENTADO")),
        sse_tool_call("read_file", json!({ "path": "README.es.md" })),
        sse_tool_call("write_file", page("oai chat")),
        sse_text("Página creada"),
        sse_text("Terminado"),
    ])
    .await;
    let ws = tmp_ws("gate");
    std::fs::write(ws.join("README.es.md"), "Comando real: oai chat\n").unwrap();
    let cfg = config(&url, WRITER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "lee su README.md y crea una página en web/").await.unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("web/index.html")).unwrap().trim(), "oai chat");
    let reqs = mock.requests.lock().unwrap();
    assert!(reqs[0]["messages"].to_string().contains("README.es.md"), "el manager conoce el nombre real");
    assert!(reqs[1]["messages"].to_string().contains("FUENTE OBLIGATORIA"));
    assert!(reqs[2]["messages"].to_string().contains("ERROR FUENTE SIN LEER"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn stubborn_model_is_not_deadlocked_but_the_report_warns() {
    let w = |n: u8| sse_tool_call("write_file", json!({ "path": "p.html", "content": format!("v{}", n) }));
    let (url, _mock) = start_mock(vec![w(1), w(2), w(3), sse_text("Hecho")]).await;
    let ws = tmp_ws("stubborn");
    std::fs::write(ws.join("SPEC.md"), "x").unwrap();
    let cfg = config(&url, WRITER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "dev", "crea p.html según SPEC.md", None).await.unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("p.html")).unwrap().trim(), "v3");
    assert!(rep.summary_deliverable.contains("AVISO DEL HARNESS"), "{}", rep.summary_deliverable);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn roles_alternate_for_strict_chat_templates() {
    let (url, mock) = start_mock(vec![
        sse_text(r#"<tool_call>{"name":"read_file","arguments":{"path":"a.txt"#),
        sse_text("Listo"),
        sse_text("Listo otra vez"),
    ])
    .await;
    let ws = tmp_ws("roles");
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let mut s = crate::core::orchestrator::OrchestratorSession::new(&cfg, &ws);
    s.messages.push(crate::core::client::ChatMessage::user("[MEMORIA COMPACTADA] - x"));
    for goal in ["uno", "dos"] {
        crate::core::orchestrator::run_orchestrator_with_session(&mut s, &client, &cfg, &ws, goal).await.unwrap();
    }
    for r in mock.requests.lock().unwrap().iter() {
        let roles: Vec<&str> = r["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert!(roles.windows(2).all(|w| w[0] != w[1]), "{:?}", roles);
    }
    let _ = std::fs::remove_dir_all(&ws);
}

/// Servidor MCP mínimo (Node): saluda, pide `ping` y ofrece una herramienta que falla a voluntad.
const FAKE_MCP: &str = r#"
const rl=require('readline').createInterface({input:process.stdin});const out=o=>console.log(JSON.stringify({jsonrpc:'2.0',...o}));
rl.on('line',l=>{const m=JSON.parse(l);if(m.id===undefined||!m.method)return;
if(m.method==='initialize'){console.log('ruido');out({id:'p',method:'ping'});out({id:m.id,result:{protocolVersion:'2025-06-18',capabilities:{}}})}
else if(m.method==='tools/list')out({id:m.id,result:{tools:[{name:'abrir',description:'Abre',inputSchema:{type:'object',properties:{url:{type:'string'}}}},{name:'otra',inputSchema:{type:'object'}}]}});
else out({id:m.id,result:{isError:m.params.arguments.url==='mal',content:[{type:'text',text:'pid='+process.pid+' '+m.params.arguments.url}]}})});
"#;

const E2E: &str = r#"
  probador:
    model: m
    max_iterations: 6
    system_prompt: "probador"
    allowed_tools: ["mcp:web"]
"#;

fn with_mcp(url: &str, server: &str) -> HarnessConfig {
    let mut cfg = config(url, E2E);
    cfg.mcp_servers.insert("web".into(), serde_yaml::from_str(server).unwrap());
    cfg.validate().unwrap();
    cfg
}

#[tokio::test]
async fn mcp_tools_reach_the_model_run_and_die_with_the_agent() {
    if crate::tools::mcp_client::resolve_program("node").is_none() {
        eprintln!("sin node: prueba omitida");
        return;
    }
    let ws = tmp_ws("mcp");
    std::fs::write(ws.join("srv.js"), FAKE_MCP).unwrap();
    let (url, mock) = start_mock(vec![
        sse_tool_call("mcp__web__abrir", json!({"url": "bien"})),
        sse_tool_call("mcp__web__abrir", json!({"url": "mal"})),
        sse_tool_call("mcp__web__otra", json!({})),
        sse_text("Listo"),
    ])
    .await;
    let cfg = with_mcp(&url, "{command: node, args: [srv.js], tools: [abrir], auto_approve: true}");
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let r = run_disposable_subagent(&client, &cfg, &ws, "probador", "prueba", None).await.unwrap();
    assert_eq!(r.status, "COMPLETED");
    let reqs = mock.requests.lock().unwrap().clone();
    let tools: Vec<&str> = reqs[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    assert_eq!(tools, ["mcp__web__abrir"]);
    let results: Vec<String> = reqs[3]["messages"].as_array().unwrap().iter()
        .filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap().to_string()).collect();
    assert!(results[0].contains(" bien") && !results[0].starts_with("[ERROR"), "{:?}", results);
    assert!(results[1].starts_with("[ERROR MCP"), "{:?}", results);
    assert!(results[2].contains("no está"), "{:?}", results);
    // El servidor no sobrevive al subagente
    let pid: u32 = results[0].split("pid=").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
    let mut sys = sysinfo::System::new().unwrap();
    let p = sysinfo::Pid::from_u32(pid);
    for _ in 0..40 {
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[p]), true);
        if sys.process(p).is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(sys.process(p).is_none(), "el servidor MCP sigue vivo");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_missing_mcp_server_is_told_to_the_agent() {
    let ws = tmp_ws("mcp_no");
    let (url, mock) = start_mock(vec![sse_text("No pude probarlo")]).await;
    let cfg = with_mcp(&url, "{command: no-existe-este-programa}");
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_disposable_subagent(&client, &cfg, &ws, "probador", "prueba", None).await.unwrap();
    let first = mock.requests.lock().unwrap()[0].to_string();
    assert!(first.contains("HERRAMIENTAS MCP NO DISPONIBLES"), "{}", first);
    let _ = std::fs::remove_dir_all(&ws);
}

const EDITOR: &str = r#"
  dev:
    model: m
    max_iterations: 8
    system_prompt: "dev"
    allowed_tools: [read_file, write_file, apply_diff]
"#;

#[tokio::test]
async fn existing_files_are_not_overwritten_blindly_and_do_not_modify_still_verifies() {
    let ws = tmp_ws("ciego");
    std::fs::write(ws.join("a.txt"), "original\n").unwrap();
    let write = || sse_tool_call("write_file", json!({"path": "a.txt", "content": "nuevo\n"}));
    let (url, mock) = start_mock(vec![write(), sse_tool_call("read_file", json!({"path": "a.txt"})), write(), sse_text("Hecho")]).await;
    let mut cfg = config(&url, EDITOR);
    cfg.verify_command = Some("exit 0".into());
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let r = run_disposable_subagent(&client, &cfg, &ws, "dev", "Corrige a.txt; no modifiques los tests", None).await.unwrap();
    assert_eq!(r.status, "COMPLETED_VERIFIED");
    assert!(mock.requests.lock().unwrap()[1].to_string().contains("SOBRESCRITURA A CIEGAS"));
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "nuevo\n");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn an_empty_answer_is_not_a_completed_task() {
    let ws = tmp_ws("vacia");
    let (url, _mock) = start_mock(vec![sse_text(""), sse_text("")]).await;
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let r = run_disposable_subagent(&client, &cfg, &ws, "explorer", "mira", None).await.unwrap();
    assert_eq!(r.status, "INCOMPLETE");
    assert!(!r.is_progress());
    let _ = std::fs::remove_dir_all(&ws);
}

const DEV: &str = "  dev:\n    model: sub\n    max_iterations: 4\n    allowed_tools: [read_file, write_file]\n    system_prompt: \"Edita.\"\n";

fn last_user_text(req: &Value) -> String {
    req["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn repeated_reviews_send_the_manager_back_to_the_request() {
    let delegate = |who: &str, n: usize| sse_tool_call("delegate_subagent", json!({ "agent_name": who, "task_brief": format!("encargo {}", n) }));
    let mut script = vec![delegate("dev", 0), sse_tool_call("write_file", json!({ "path": "web/a.html", "content": "<p>x</p>" })), sse_text("escrito")];
    for n in 1..=3 {
        script.push(delegate("explorer", n));
        script.push(sse_text("revisado"));
    }
    script.push(sse_text("Informe final"));
    let (url, mock) = start_mock(script).await;
    let ws = tmp_ws("reviews");
    let cfg = config(&url, &format!("{}{}", EXPLORER, DEV));
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "haz una página interactiva en web/").await.unwrap();
    assert!(sum.completed && sum.final_response.contains("Informe final"));
    let reqs = mock.requests.lock().unwrap();
    let dev = last_user_text(&reqs[1]);
    assert!(dev.contains("PETICIÓN ORIGINAL") && dev.contains("página interactiva en web/"), "{}", dev);
    // Quien solo revisa no recibe la petición: un modelo pequeño la tomaba como encargo propio.
    let reviewer = last_user_text(reqs.iter().find(|r| r.to_string().contains("Explora.")).unwrap());
    assert!(!reviewer.contains("página interactiva en web/") && reviewer.contains("TU PAPEL"), "{}", reviewer);
    let with_control = reqs.iter().filter(|r| r.to_string().contains("CONTROL DE CIERRE")).count();
    assert_eq!(with_control, 1, "solo tras la tercera revisión");
    assert!(reqs.last().unwrap().to_string().contains("van 3 revisiones"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn running_out_of_time_ends_with_a_report() {
    use crate::core::source_gate::SourceGate;
    let ws = tmp_ws("time");
    assert!(!SourceGate::from_request(&ws, "x").time_is_up());
    assert!(!SourceGate::from_request(&ws, "x").with_minutes(5).time_is_up());
    // Un subagente al que se le acabó el tiempo no abre pasos nuevos: solo resume
    let (url, mock) = start_mock(vec![sse_text("Resumen: hecho A, falta B")]).await;
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let gate = SourceGate::from_request(&ws, "pide algo").already_closing();
    let rep = crate::core::subagent::run_subagent_with_sources(&client, &cfg, &ws, &task("explorer", "mira"), &gate).await.unwrap();
    assert_eq!(rep.status, "TIME_LIMIT");
    assert!(rep.summary_deliverable.contains("falta B") && !rep.is_progress());
    assert!(mock.requests.lock().unwrap()[0]["tools"].is_null());
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_reviewer_that_rewrites_a_file_from_the_shell_is_reported() {
    let ws = tmp_ws("revisor");
    let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&ws).output().unwrap().status.success());
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@e.com"]);
    git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("index.html"), "buena\n").unwrap();
    let agents = "  revisor:\n    model: sub\n    max_iterations: 4\n    allowed_tools: [read_file, shell_exec]\n    system_prompt: \"Revisa.\"\n";
    for (command, altered) in [("echo otra > index.html", true), ("echo nota > nuevo.txt", false)] {
        std::fs::write(ws.join("index.html"), "buena\n").unwrap();
        let (url, _mock) = start_mock(vec![sse_tool_call("shell_exec", json!({ "command": command })), sse_text("Todo bien")]).await;
        let mut cfg = config(&url, agents);
        cfg.context_budget.auto_git_checkpoint = true;
        cfg.permissions.mode = "yolo".into();
        let client = LlamaClient::new(cfg.server.clone()).unwrap();
        let r = run_disposable_subagent(&client, &cfg, &ws, "revisor", "revisa index.html", None).await.unwrap();
        assert_eq!(std::fs::read(ws.join("index.html")).unwrap() != b"buena\n", altered, "el comando no se ejecutó como se esperaba");
        let warned = r.summary_deliverable.contains("AVISO DEL HARNESS") && r.summary_deliverable.contains("index.html") && r.summary_deliverable.contains("git_rollback");
        assert_eq!(warned, altered, "{}", r.summary_deliverable);
    }
    assert!(ws.join("nuevo.txt").exists());
    let _ = std::fs::remove_dir_all(&ws);
}

const CODER: &str = "  dev:\n    model: sub\n    max_iterations: 6\n    allowed_tools: [read_file, write_file, apply_diff]\n    system_prompt: \"Programa.\"\n";

fn tool_names(req: &Value) -> Vec<String> {
    req["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect()
}

/// Respuesta cortada por `max_tokens` a mitad de los argumentos de una herramienta.
fn sse_cut_call(name: &str, partial_args: &str) -> Reply {
    Reply::Sse(format!(
        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"name\":\"{}\",\"arguments\":{}}}}}]}}}}]}}\n\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"length\"}}],\"usage\":{{\"prompt_tokens\":120,\"completion_tokens\":900}}}}\n\n\
         data: [DONE]\n\n",
        name,
        serde_json::to_string(partial_args).unwrap()
    ))
}

#[tokio::test]
async fn a_capable_model_writes_by_itself_and_a_small_one_delegates() {
    for (model, direct) in [("qwen4-35b", true), ("qwen35-4b", false)] {
        let (url, mock) = start_mock(vec![sse_text("Hecho.")]).await;
        let ws = tmp_ws("modo");
        let mut cfg = config(&url, CODER);
        cfg.agents.get_mut("ti_manager").unwrap().model = model.into();
        let client = LlamaClient::new(cfg.server.clone()).unwrap();
        // El servidor simulado declara 8K por modelo: con tan poco contexto, hasta uno grande va guiado
        run_orchestrator(&client, &cfg, &ws, "haz algo").await.unwrap();
        assert!(!tool_names(&mock.requests.lock().unwrap()[0]).contains(&"write_file".to_string()));

        cfg.autonomy = if direct { "direct" } else { "guided" }.into();
        run_orchestrator(&client, &cfg, &ws, "haz algo").await.unwrap();
        let reqs = mock.requests.lock().unwrap();
        let names = tool_names(&reqs[1]);
        assert_eq!(names.contains(&"write_file".to_string()), direct, "{:?}", names);
        assert_eq!(names.contains(&"append_file".to_string()), direct);
        // Ningún agente tiene consola en esta config: el modo directo no la añade
        assert!(!names.contains(&"shell_exec".to_string()) && names.contains(&"delegate_subagent".to_string()));
        let _ = std::fs::remove_dir_all(&ws);
    }
}

#[tokio::test]
async fn direct_mode_gets_failed_checks_back_and_tells_the_user_what_remains() {
    let (url, mock) = start_mock(vec![
        sse_tool_call("write_file", json!({ "path": "a.txt", "content": "uno\n" })),
        sse_text("Listo."),
        sse_text("Listo otra vez."),
        sse_text("No puedo más."),
    ])
    .await;
    let ws = tmp_ws("cierre");
    let mut cfg = config(&url, CODER);
    cfg.autonomy = "direct".into();
    cfg.verify_command = Some("git este-comando-no-existe".into());
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let out = run_orchestrator(&client, &cfg, &ws, "crea a.txt").await.unwrap();
    assert!(ws.join("a.txt").is_file());
    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 4, "dos rondas de corrección como máximo");
    assert!(last_user_text(&reqs[2]).contains("COMPROBACIÓN AUTOMÁTICA") && last_user_text(&reqs[2]).contains("este-comando-no-existe"));
    assert!(out.final_response.starts_with("No puedo más.") && out.final_response.contains("Sigue fallando"), "{}", out.final_response);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_file_cut_by_the_length_limit_is_kept_and_continued() {
    let lines: String = (1..=20).map(|i| format!("línea \\\"{}\\\" con c:\\\\ruta\\n", i)).collect();
    let (url, mock) = start_mock(vec![
        sse_cut_call("write_file", &format!("{{\"path\":\"largo.md\",\"content\":\"{}a medi", lines)),
        sse_tool_call("append_file", json!({ "path": "largo.md", "content": "FIN\n" })),
        sse_text("Completo."),
    ])
    .await;
    let ws = tmp_ws("corte");
    let cfg = config(&url, CODER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "dev", "escribe largo.md", None).await.unwrap();
    assert_eq!(rep.status, "COMPLETED");
    let text = std::fs::read_to_string(ws.join("largo.md")).unwrap();
    assert_eq!(text.lines().count(), 21, "{}", text);
    assert!(text.starts_with("línea \"1\" con c:\\ruta\n") && text.ends_with("línea \"20\" con c:\\ruta\nFIN\n") && !text.contains("a medi"));
    let reqs = mock.requests.lock().unwrap();
    let told = reqs[1]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(told.contains("ARCHIVO INCOMPLETO") && told.contains("append_file"), "{}", told);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_cut_rewrite_never_replaces_a_complete_file() {
    let half: String = (1..=20).map(|i| format!("nueva {}\\n", i)).collect();
    let (url, _mock) = start_mock(vec![
        sse_tool_call("read_file", json!({ "path": "a.md" })),
        sse_cut_call("write_file", &format!("{{\"path\":\"a.md\",\"content\":\"{}", half)),
        sse_text("No pude."),
    ])
    .await;
    let ws = tmp_ws("corte2");
    std::fs::write(ws.join("a.md"), "original completo\n").unwrap();
    let cfg = config(&url, CODER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_disposable_subagent(&client, &cfg, &ws, "dev", "reescribe a.md", None).await.unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("a.md")).unwrap(), "original completo\n");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_subagent_that_keeps_advancing_is_not_cut_by_its_step_budget() {
    let ws = tmp_ws("pasos");
    let mut script: Vec<Reply> = Vec::new();
    // `EXPLORER` declara 4 pasos y el encargo necesita 9
    for i in 0..9 {
        std::fs::write(ws.join(format!("f{}.txt", i)), format!("dato {}\n", i)).unwrap();
        script.push(sse_tool_call("read_file", json!({ "path": format!("f{}.txt", i) })));
    }
    script.push(sse_text("Leídos los nueve"));
    let (url, mock) = start_mock(script).await;
    let cfg = config(&url, EXPLORER);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let rep = run_disposable_subagent(&client, &cfg, &ws, "explorer", "resume los archivos", None).await.unwrap();
    assert_eq!((rep.status.as_str(), rep.iterations_used), ("COMPLETED", 10));
    assert!(!mock.requests.lock().unwrap().last().unwrap().to_string().contains("CORRECTIVO"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_proven_loop_closes_with_a_report_and_slow_progress_does_not() {
    let ws = tmp_ws("bucle");
    std::fs::write(ws.join("a.txt"), "hola\n").unwrap();
    for i in 0..14 {
        std::fs::write(ws.join(format!("n{}.txt", i)), format!("{}\n", i)).unwrap();
    }
    // Catorce turnos leyendo cosas distintas: antes se pausaba a los diez
    let mut script: Vec<Reply> = (0..14).map(|i| sse_tool_call("read_file", json!({ "path": format!("n{}.txt", i) }))).collect();
    script.push(sse_text("Informe completo"));
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, EXPLORER);
    cfg.agents.get_mut("ti_manager").unwrap().max_iterations = 0;
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "resume todo").await.unwrap();
    assert!(sum.completed && sum.final_response.contains("Informe completo"), "{}", sum.final_response);
    assert!(!mock.requests.lock().unwrap().last().unwrap().to_string().contains("ANTI-DIVAGACIÓN"));

    // La misma lectura sin fin sí se corta, y el usuario recibe un informe
    let mut script: Vec<Reply> = (0..6).map(|_| sse_tool_call("read_file", json!({ "path": "a.txt" }))).collect();
    script.push(sse_text("Solo pude leer a.txt"));
    let (url, _mock) = start_mock(script).await;
    cfg.server.base_url = url;
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "resume todo").await.unwrap();
    assert!(!sum.completed && sum.final_response.contains("Solo pude leer") && sum.final_response.contains("repetía"), "{}", sum.final_response);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_subagent_asks_and_resumes_with_everything_it_already_knew() {
    let ws = tmp_ws("resume");
    std::fs::write(ws.join("notas.txt"), "clave: azul\n").unwrap();
    let (url, mock) = start_mock(vec![
        sse_tool_call("delegate_subagent", json!({ "agent_name": "dev", "task_brief": "crea a.txt según notas.txt", "files": ["a.txt"] })),
        sse_tool_call("read_file", json!({ "path": "notas.txt" })),
        sse_text("Me falta un dato.\nPREGUNTA: ¿en qué idioma?"),
        sse_tool_call("delegate_subagent", json!({ "agent_name": "dev", "task_brief": "En español.", "resume": "dev-1" })),
        sse_tool_call("write_file", json!({ "path": "a.txt", "content": "azul" })),
        sse_text("Creado a.txt"),
        sse_text("Listo"),
    ])
    .await;
    let cfg = config(&url, DEV);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "haz lo de las notas").await.unwrap();
    assert!(sum.completed && ws.join("a.txt").exists());
    let reqs = mock.requests.lock().unwrap();
    let asked = reqs[3].to_string();
    assert!(asked.contains("NEEDS_INPUT") && asked.contains("¿en qué idioma?") && asked.contains("dev-1"), "{}", asked);
    // El retomado conserva la lectura anterior y recibe la respuesta
    let resumed = reqs[4].to_string();
    assert!(resumed.contains("clave: azul") && resumed.contains("En español.") && resumed.contains("crea a.txt"), "{}", resumed);
    // El manager nunca ve lo que leyó el subagente
    assert!(!reqs[6].to_string().contains("clave: azul"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn what_was_read_travels_with_the_assignment_and_missing_files_are_noticed() {
    let ws = tmp_ws("paquete");
    std::fs::write(ws.join("contrato.md"), "puerto 8123\n").unwrap();
    let (url, mock) = start_mock(vec![
        sse_tool_call("read_file", json!({ "path": "contrato.md" })),
        sse_tool_call("delegate_subagent", json!({ "agent_name": "explorer", "task_brief": "crea x.txt", "files": ["x.txt"] })),
        sse_tool_call("delegate_subagent", json!({ "agent_name": "dev", "task_brief": "crea x.txt según contrato.md", "files": ["x.txt"] })),
        sse_text("Hecho"),
        sse_text("Sigo sin crearlo"),
        sse_text("Fin"),
    ])
    .await;
    let cfg = config(&url, &format!("{}{}", EXPLORER, DEV));
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "monta el servicio").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    // Quien no puede escribir no recibe el encargo: se avisa sin gastar un turno suyo
    assert!(reqs[2]["model"] == "mgr" && reqs[2].to_string().contains("Pueden hacerlo: dev."));
    let first = last_user_text(&reqs[3]);
    assert!(first.contains("puerto 8123") && first.contains("no hace falta que los vuelvas a abrir"), "{}", first);
    assert!(last_user_text(&reqs[4]).contains("ENTREGA INCOMPLETA"));
    let report = reqs[5].to_string();
    assert!(report.contains("Estado: INCOMPLETE") && report.contains("no existe x.txt"), "{}", report);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn what_was_read_is_noted_before_it_leaves_the_context() {
    let ws = tmp_ws("apuntes");
    for n in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        let text: String = (1..=250).map(|l| if l == 200 { format!("Causa: fallo de {n}\n") } else { format!("{l} lectura normal\n") }).collect();
        std::fs::write(ws.join(n), text).unwrap();
    }
    let read = |p: &str| sse_tool_call("read_file", json!({ "path": p }));
    let (url, mock) = start_mock(vec![read("a.txt"), read("b.txt"), read("c.txt"), read("d.txt"), sse_text("Informe")]).await;
    let mut cfg = config(&url, "");
    cfg.autonomy = "direct".into();
    cfg.context_budget.delegate_above_tokens = Some(0);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "resume las causas").await.unwrap();
    assert!(mock.other.lock().unwrap().iter().any(|(k, _)| k == "APUNTES"));
    let reqs = mock.requests.lock().unwrap();
    let seen = reqs.last().unwrap()["messages"].to_string();
    // Cada causa sigue a la vista: anotada, o en la lectura que aún está entera
    for n in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        assert!(seen.contains(&format!("Causa: fallo de {n}")), "{n}: {seen}");
    }
    assert!(seen.contains("- DATO a.txt:200 — Causa: fallo de a.txt"), "{seen}");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn long_work_is_handed_over_and_short_work_is_not() {
    let ws = tmp_ws("larga");
    for n in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(ws.join(n), format!("{} linea de datos\n", n).repeat(250)).unwrap();
    }
    std::fs::write(ws.join("corto.txt"), "detalle\n").unwrap();
    let read = |p: &str| sse_tool_call("read_file", json!({ "path": p }));
    let (url, mock) = start_mock(vec![
        read("a.txt"),
        read("b.txt"),
        // Pasado el límite: lo grande se rechaza, un detalle corto no
        read("c.txt"),
        read("corto.txt"),
        sse_tool_call("delegate_subagent", json!({ "agent_name": "explorer", "task_brief": "resume c.txt" })),
        sse_text("c.txt son datos"),
        sse_text("Informe"),
    ])
    .await;
    let mut cfg = config(&url, &format!("{}{}", EXPLORER, DEV));
    cfg.autonomy = "direct".into();
    cfg.context_budget.delegate_above_tokens = Some(3000);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "resume los datos").await.unwrap();
    assert!(sum.completed && sum.subagents_invoked == 1);
    let reqs = mock.requests.lock().unwrap();
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].to_string();
    assert!(!last_tool(2).contains("TAREA LARGA"), "la lectura que cruza el límite no se tira");
    let refused = last_tool(3);
    assert!(refused.contains("TAREA LARGA") && refused.contains("`explorer`") && refused.contains("`dev`"), "{}", refused);
    assert!(last_tool(4).contains("detalle"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_refused_file_is_not_forgotten() {
    let ws = tmp_ws("olvido");
    for n in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(ws.join(n), format!("{} linea de datos\n", n).repeat(250)).unwrap();
    }
    std::fs::write(ws.join("corto.txt"), "detalle\n").unwrap();
    let read = |p: &str| sse_tool_call("read_file", json!({ "path": p }));
    let script = vec![read("a.txt"), read("c.txt"), read("d.txt"), read("corto.txt"), read("c.txt"), read("corto.txt"), sse_text("Fin")];
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, &format!("{}{}", EXPLORER, DEV));
    cfg.autonomy = "direct".into();
    cfg.agents.get_mut("ti_manager").unwrap().max_iterations = 0;
    cfg.context_budget.delegate_above_tokens = Some(1500);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "resume los datos").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    // A quien solo ha leído se le recuerda que puede buscar o contestar, y una sola vez
    assert!(last_tool(2).contains("TAREA LARGA") && last_tool(2).contains("responde que no consta"));
    // Después cede, pero recuerda lo que falta hasta que se lee
    let d = last_tool(3);
    assert!(d.contains("d.txt linea") && d.contains("[SIN LEER]: c.txt."), "{}", &d[d.len() - 300..]);
    assert!(last_tool(4).contains("[SIN LEER]: c.txt."));
    assert!(last_tool(5).contains("c.txt linea") && !last_tool(5).contains("SIN LEER") && !last_tool(6).contains("SIN LEER"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn existing_code_is_joined_without_the_model_reading_or_rewriting_it() {
    let ws = tmp_ws("copiar");
    std::fs::create_dir_all(ws.join("mod")).unwrap();
    for (n, v) in [("uno", 3), ("dos", 7)] {
        std::fs::write(ws.join(format!("mod/{}.js", n)), format!("const BASE = {};\n\nexport const {} = () => BASE;\n", v, n)).unwrap();
    }
    let copy = |extra: serde_json::Value| {
        let mut a = json!({ "path": "todo.js", "from": ["mod/*.js"] });
        a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        sse_tool_call("copy_code", a)
    };
    let lost = sse_tool_call("copy_code", json!({ "path": "todo.js", "from": ["mod/tres.js"] }));
    let by_hand = sse_tool_call("copy_code", json!({ "path": "otro.js", "from": ["mod/uno.js#const BASE=const B1,uno=uno", "mod/dos.js"] }));
    let script = vec![copy(json!({})), copy(json!({ "on_conflict": "rename" })), copy(json!({})), lost, by_hand, sse_text("Hecho.")];
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, CODER);
    cfg.autonomy = "direct".into();
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "une mod/uno.js y mod/dos.js en todo.js").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    assert!(tool_names(&reqs[0]).contains(&"copy_code".to_string()));
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(last_tool(1).starts_with("[CHOQUE DE NOMBRES]") && last_tool(1).contains("`BASE`"), "{}", last_tool(1));
    assert!(last_tool(2).starts_with("[OK] Copiado"), "{}", last_tool(2));
    assert!(last_tool(3).contains("ya tenía todo"), "{}", last_tool(3));
    assert!(last_tool(4).contains("hay: dos.js, uno.js"), "{}", last_tool(4));
    assert!(last_tool(1).contains(r#""on_conflict":"rename""#), "{}", last_tool(1));
    assert!(last_tool(5).starts_with("[OK] Copiado"), "{}", last_tool(5));
    assert!(std::fs::read_to_string(ws.join("otro.js")).unwrap().starts_with("const B1 = 3;"));
    let text = std::fs::read_to_string(ws.join("todo.js")).unwrap();
    assert_eq!(text, "const BASE_DOS = 7;\n\nexport const dos = () => BASE_DOS;\n\nconst BASE_UNO = 3;\n\nexport const uno = () => BASE_UNO;\n");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn retyping_known_code_is_answered_with_the_copy_tool() {
    let ws = tmp_ws("reescribir");
    std::fs::create_dir_all(ws.join("mod")).unwrap();
    let body = |k: &str| (0..45).map(|i| format!("export const {}{} = {} * 2;\n", k, i, i)).collect::<String>();
    std::fs::write(ws.join("mod/uno.js"), body("uno")).unwrap();
    std::fs::write(ws.join("mod/dos.js"), body("dos")).unwrap();
    let write = || sse_tool_call("write_file", json!({ "path": "todo.js", "content": body("uno") }));
    let script = vec![sse_tool_call("read_file", json!({ "path": "mod/uno.js" })), write(), write(), sse_text("Hecho.")];
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, CODER);
    cfg.autonomy = "direct".into();
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "Une las clases de mod/ en un solo archivo, todo.js").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    // La petición ya llega con la llamada exacta
    let first = reqs[0]["messages"].to_string();
    assert!(first.contains("CONSEJO DEL PROGRAMA") && first.contains("mod/*.js"), "{}", first);
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(last_tool(2).contains("`mod/uno.js`") && last_tool(2).contains("copy_code"), "{}", last_tool(2));
    // Se dice una vez; si insiste, se respeta
    assert!(last_tool(3).starts_with("[OK]"), "{}", last_tool(3));
    assert_eq!(std::fs::read_to_string(ws.join("todo.js")).unwrap(), body("uno"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn copying_most_of_a_folder_names_the_file_left_behind() {
    let ws = tmp_ws("olvidado");
    std::fs::create_dir_all(ws.join("mod")).unwrap();
    for n in ["a", "b", "c", "d"] {
        std::fs::write(ws.join(format!("mod/{}.js", n)), format!("export const {} = 1;\n", n)).unwrap();
    }
    let copy = |from: &[&str]| sse_tool_call("copy_code", json!({ "path": "todo.js", "from": from }));
    let script = vec![copy(&["mod/a.js", "mod/b.js", "mod/c.js"]), copy(&["mod/*.js"]), sse_text("Hecho.")];
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, CODER);
    cfg.autonomy = "direct".into();
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "une mod/ en todo.js").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(last_tool(1).contains("también está d.js"), "{}", last_tool(1));
    assert!(last_tool(2).starts_with("[OK] Copiado") && !last_tool(2).contains("OJO"), "{}", last_tool(2));
    assert_eq!(std::fs::read_to_string(ws.join("todo.js")).unwrap().matches("export const").count(), 4);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_file_that_left_the_context_is_given_back_before_it_is_rewritten() {
    let ws = tmp_ws("olvidado");
    let names = ["a.js", "b.js", "c.js", "d.js", "e.js"];
    for n in names {
        let body: String = (1..=60).map(|l| format!("export const {}{l} = {}; // valor propio del módulo\n", &n[..1], l * 37)).collect();
        std::fs::write(ws.join(n), body).unwrap();
    }
    let read = |p: &str| sse_tool_call("read_file", json!({ "path": p }));
    let write = |p: &str, t: &str| sse_tool_call("write_file", json!({ "path": p, "content": t }));
    let mut script: Vec<Reply> = names.iter().map(|n| read(n)).collect();
    // e.js sigue a la vista; a.js ya no; nuevo.js no existía y lo escribió él
    script.extend([write("e.js", "export const e = 1;\n"), write("a.js", "inventado\n"), write("a.js", "corregido\n"), write("nuevo.js", "1\n"), write("nuevo.js", "2\n"), sse_text("Hecho.")]);
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, CODER);
    cfg.autonomy = "direct".into();
    cfg.agents.get_mut("ti_manager").unwrap().max_iterations = 0;
    cfg.context_budget.delegate_above_tokens = Some(0);
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "migra los módulos").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(last_tool(6).starts_with("[OK]"), "lo que está a la vista se escribe sin más: {}", last_tool(6));
    let back = last_tool(7);
    assert!(back.starts_with("[AÚN NO SE ESCRIBIÓ NADA]") && back.contains("export const a60 = 2220;"), "{back}");
    assert!((8..=10).all(|i| last_tool(i).starts_with("[OK]")), "si insiste, o si el archivo es suyo, se respeta");
    assert_eq!(std::fs::read_to_string(ws.join("a.js")).unwrap(), "corregido\n");
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_big_file_is_not_replaced_by_a_fragment_without_a_warning() {
    let ws = tmp_ws("perdida");
    let whole = (0..300).map(|i| format!("linea {}\n", i)).collect::<String>();
    std::fs::write(ws.join("a.txt"), &whole).unwrap();
    let write = |t: &str| sse_tool_call("write_file", json!({ "path": "a.txt", "content": t }));
    let read = sse_tool_call("read_file", json!({ "path": "a.txt" }));
    let script = vec![read, write("solo esto\n"), write("solo esto\n"), sse_text("Hecho.")];
    let (url, mock) = start_mock(script).await;
    let mut cfg = config(&url, CODER);
    cfg.autonomy = "direct".into();
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "resume a.txt").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    let last_tool = |i: usize| reqs[i]["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    assert!(last_tool(2).contains("300 líneas y tu versión solo 1"), "{}", last_tool(2));
    assert!(last_tool(3).starts_with("[OK]"), "si insiste, se respeta: {}", last_tool(3));
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn a_link_nobody_opened_is_told_to_the_writer_the_manager_and_the_user() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page = format!("http://{}/", site.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = site.accept().await {
            let _ = s.read(&mut [0u8; 4096]).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\nversion 6.5").await;
        }
    });
    let report = "La versión es 6.5: https://inventada-e2e.dev/info y https://dada-e2e.dev/guia";
    let (url, mock) = start_mock(vec![
        sse_tool_call("delegate_subagent", json!({ "agent_name": "dev", "task_brief": "investiga https://inventada-e2e.dev/info y escribe informe.md" })),
        sse_tool_call("web_rag", json!({ "url": page })),
        sse_tool_call("write_file", json!({ "path": "informe.md", "content": report })),
        sse_tool_call("read_file", json!({ "path": "informe.md" })),
        sse_text(report),
        sse_text(report),
    ])
    .await;
    let ws = tmp_ws("enlaces");
    let mut cfg = config(&url, &DEV.replace("write_file", "web_rag, write_file"));
    cfg.permissions.allowed_private_hosts = vec!["127.0.0.1".into()];
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "haz un informe a partir de https://dada-e2e.dev/guia").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    let noted = |t: &str| t.contains("https://inventada-e2e.dev/info (no salió en ninguna búsqueda") && !t.contains("guia (");
    assert!(reqs[3].to_string().contains("[ENLACES SIN ABRIR]") && noted(&reqs[3].to_string()), "{}", reqs[3]);
    assert!(ws.join("informe.md").is_file(), "avisar no impide escribir");
    assert!(noted(&reqs[5].to_string()) && noted(&sum.final_response), "{}", sum.final_response);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn documents_are_opened_with_read_file_and_web_addresses_with_web_rag() {
    let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page = format!("http://{}/", site.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = site.accept().await {
            let _ = s.read(&mut [0u8; 4096]).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\ndato de la web").await;
        }
    });
    let (url, mock) = start_mock(vec![
        sse_tool_call("delegate_subagent", json!({ "agent_name": "dev", "task_brief": "resume el contrato" })),
        sse_tool_call("list_files", json!({})),
        sse_tool_call("list_files", json!({ "max_depth": 2 })),
        sse_tool_call("read_file", json!({ "path": page })),
        sse_text("listo"),
        sse_text("listo"),
    ])
    .await;
    let ws = tmp_ws("documentos-aviso");
    std::fs::write(ws.join("contrato.docx"), crate::tools::documents::tests::docx("<w:p/>")).unwrap();
    let mut cfg = config(&url, &DEV.replace("write_file", "web_rag, list_files, write_file"));
    cfg.permissions.allowed_private_hosts = vec!["127.0.0.1".into()];
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    run_orchestrator(&client, &cfg, &ws, "resume el contrato").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    assert!(reqs[2].to_string().contains("abre directamente Word"), "{}", reqs[2]);
    assert_eq!(reqs[4].to_string().matches("abre directamente Word").count(), 1, "se dice una vez");
    assert!(reqs[4].to_string().contains("dato de la web") && reqs[4].to_string().contains("se abrió con `web_rag`"), "{}", reqs[4]);
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn asking_for_one_more_tool_at_the_end_still_gives_the_user_an_answer() {
    let mut script: Vec<_> = (0..7).map(|_| sse_tool_call("read_file", json!({ "path": "a.txt" }))).collect();
    script.push(sse_text("No aparece en a.txt"));
    let (url, mock) = start_mock(script).await;
    let ws = tmp_ws("cierre");
    std::fs::write(ws.join("a.txt"), "hola").unwrap();
    let mut cfg = config(&url, DEV);
    cfg.agents.get_mut("ti_manager").unwrap().max_iterations = 0;
    let client = LlamaClient::new(cfg.server.clone()).unwrap();
    let sum = run_orchestrator(&client, &cfg, &ws, "¿qué versión dice a.txt?").await.unwrap();
    let reqs = mock.requests.lock().unwrap();
    assert!(!sum.completed && sum.final_response.contains("No aparece en a.txt"), "{} peticiones: {}", reqs.len(), sum.final_response);
    let last = reqs.last().unwrap();
    assert!(last["tools"].is_null() && last["messages"].as_array().unwrap().iter().all(|m| m["role"] != "tool" && m["tool_calls"].is_null()), "{}", last);
    let _ = std::fs::remove_dir_all(&ws);
}
