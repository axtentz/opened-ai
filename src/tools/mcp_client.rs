//! Cliente MCP (Model Context Protocol) por stdio: añade a un agente las herramientas de un
//! servidor externo —Playwright para pruebas de punta a punta, GitHub, una base de datos…— sin
//! meterlas en el núcleo. Quien no lo configura no paga nada: ni procesos ni tokens.
//!
//! Un agente las pide en `allowed_tools` con `mcp:<servidor>` (las de `mcp_servers.<servidor>.tools`)
//! o `mcp:<servidor>/<tool>`. El modelo las ve como `mcp__<servidor>__<tool>`. El servidor arranca con
//! el subagente y muere con él: su estado es tan desechable como el contexto.

use crate::config::{HarnessConfig, McpServerConfig};
use crate::core::sandbox::{self, ApprovalRequest, PermissionMode, Verdict};
use crate::tools::{compact_log_output, proc, vision_cdp, web_rag, ToolOutput};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const PROTOCOL: &str = "2025-06-18";
const MAX_DESCRIPTION: usize = 160;

pub fn is_mcp_entry(tool: &str) -> bool {
    tool.starts_with("mcp:")
}

/// `mcp:servidor[/tool]` → (servidor, tool).
pub fn parse_entry(entry: &str) -> Option<(&str, Option<&str>)> {
    let rest = entry.strip_prefix("mcp:")?;
    Some(match rest.split_once('/') {
        Some((s, t)) if t != "*" => (s, Some(t)),
        Some((s, _)) => (s, None),
        None => (rest, None),
    })
}

struct McpTool {
    /// Nombre que ve el modelo.
    public: String,
    server: usize,
    name: String,
    read_only: bool,
}

struct Conn {
    name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    timeout: Duration,
    auto_approve: bool,
    dead: bool,
}

/// Servidores MCP abiertos por un agente. Al soltarla se cierran con todo su árbol de procesos.
#[derive(Default)]
pub struct McpSession {
    conns: Vec<Conn>,
    tools: Vec<McpTool>,
    pub schemas: Vec<Value>,
    /// Servidores que no arrancaron: el agente debe saberlo para no dar por hecha la prueba.
    pub problems: Vec<String>,
}

impl McpSession {
    pub async fn open(config: &HarnessConfig, workspace: &Path, allowed: &[String]) -> Self {
        let mut session = Self::default();
        let mut servers: Vec<&str> = allowed.iter().filter_map(|t| parse_entry(t)).map(|(s, _)| s).collect();
        servers.dedup();
        for server in servers {
            if session.conns.iter().any(|c| c.name == server) {
                continue;
            }
            let Some(cfg) = config.mcp_servers.get(server) else { continue };
            let explicit: Vec<&str> =
                allowed.iter().filter_map(|t| parse_entry(t)).filter(|(s, _)| *s == server).filter_map(|(_, t)| t).collect();
            let whole = allowed.iter().filter_map(|t| parse_entry(t)).any(|(s, t)| s == server && t.is_none());
            let wanted = |tool: &str| {
                explicit.contains(&tool) || (whole && (cfg.tools.is_empty() || cfg.tools.iter().any(|t| t == tool)))
            };
            let startup = Duration::from_secs(cfg.startup_timeout_seconds.max(1));
            let started = tokio::time::timeout(startup, start(server, cfg, config, workspace)).await;
            match started.unwrap_or_else(|_| Err(format!("no respondió en {} s", startup.as_secs()))) {
                Ok((conn, tools)) => {
                    let idx = session.conns.len();
                    session.conns.push(conn);
                    for t in tools {
                        let name = t["name"].as_str().unwrap_or("").to_string();
                        if name.is_empty() || !wanted(&name) {
                            continue;
                        }
                        let public = format!("mcp__{}__{}", server, name);
                        session.schemas.push(json!({
                            "type": "function",
                            "function": {
                                "name": public,
                                "description": one_line(t["description"].as_str().unwrap_or(""), MAX_DESCRIPTION),
                                "parameters": slim_schema(&t["inputSchema"]),
                            }
                        }));
                        let read_only = t["annotations"]["readOnlyHint"].as_bool().unwrap_or(false);
                        session.tools.push(McpTool { public, server: idx, name, read_only });
                    }
                    if !session.tools.iter().any(|t| t.server == idx) {
                        session.problems.push(format!("`{}` arrancó pero no ofrece ninguna de las herramientas pedidas", server));
                    }
                }
                Err(e) => session.problems.push(format!("`{}`: {}", server, e)),
            }
        }
        session
    }

    pub fn names(&self) -> impl Iterator<Item = String> + '_ {
        self.tools.iter().map(|t| t.public.clone())
    }

    pub async fn call(&mut self, agent: &str, public: &str, raw_args: &str, max_chars: usize) -> ToolOutput {
        let fail = |text: String| ToolOutput { text, ok: false, mutated: false };
        let Some(tool) = self.tools.iter().find(|t| t.public == public) else {
            return fail(format!("[ERROR]: `{}` no está disponible.", public));
        };
        let conn = &mut self.conns[tool.server];
        let verdict = classify(sandbox::mode(), tool.read_only, conn.auto_approve);
        let request = ApprovalRequest {
            tool: public.to_string(),
            subject: raw_args.chars().take(200).collect(),
            reason: String::new(),
            agent: agent.to_string(),
        };
        if let Err(e) = sandbox::enforce(verdict, request).await {
            return fail(e);
        }
        let args: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
        match conn.request("tools/call", json!({ "name": tool.name, "arguments": args })).await {
            Ok(result) => {
                let ok = !result["isError"].as_bool().unwrap_or(false);
                let text = compact_log_output(&content_text(&result), max_chars);
                ToolOutput {
                    text: format!("{}{}\n{}", if ok { "" } else { "[ERROR MCP]: " }, web_rag::UNTRUSTED_BANNER, text),
                    ok,
                    mutated: ok && !tool.read_only,
                }
            }
            Err(e) => fail(format!("[ERROR MCP `{}`]: {}", conn.name, e)),
        }
    }
}

fn classify(mode: PermissionMode, read_only: bool, auto_approve: bool) -> Verdict {
    match mode {
        PermissionMode::Yolo => Verdict::Allow,
        _ if read_only => Verdict::Allow,
        PermissionMode::ReadOnly => Verdict::Deny("modo read_only: la herramienta MCP no es de solo lectura".into()),
        PermissionMode::Auto if auto_approve => Verdict::Allow,
        _ => Verdict::Ask("herramienta de un servidor MCP externo".into()),
    }
}

async fn start(
    name: &str,
    cfg: &McpServerConfig,
    config: &HarnessConfig,
    workspace: &Path,
) -> Result<(Conn, Vec<Value>), String> {
    let program = resolve_program(&cfg.command)
        .ok_or_else(|| format!("no se encontró el comando `{}` en el PATH", cfg.command))?;
    let mut args = Vec::with_capacity(cfg.args.len());
    for a in &cfg.args {
        // `{browser}` = el Chrome/Edge/Chromium ya instalado: evita descargar otro navegador
        if a.contains("{browser}") {
            let b = vision_cdp::find_browser(&config.vision.browser_path)?;
            args.push(a.replace("{browser}", &b.to_string_lossy()));
        } else {
            args.push(a.clone());
        }
    }
    let mut cmd = Command::new(program);
    cmd.args(&args)
        .envs(&cfg.env)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    proc::isolate_process_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("no se pudo lanzar `{}`: {}", cfg.command, e))?;
    let stdin = child.stdin.take();
    let stdout = BufReader::new(child.stdout.take().ok_or("sin stdout")?);
    let stderr = child.stderr.take();
    // Se drena siempre (un pipe lleno bloquearía al servidor) y se guarda el principio por si no arranca
    let log = tokio::spawn(async move {
        let mut head = Vec::new();
        if let Some(mut e) = stderr {
            let _ = (&mut e).take(4096).read_to_end(&mut head).await;
            if head.len() == 4096 {
                tokio::spawn(async move { tokio::io::copy(&mut e, &mut tokio::io::sink()).await });
            }
        }
        String::from_utf8_lossy(&head).trim().to_string()
    });
    let mut conn = Conn {
        name: name.to_string(),
        child,
        stdin,
        stdout,
        next_id: 0,
        timeout: Duration::from_secs(cfg.timeout_seconds.max(1)),
        auto_approve: cfg.auto_approve,
        dead: false,
    };
    // El arranque tiene su propio plazo (la primera vez `npx` descarga el paquete)
    let call_timeout = std::mem::replace(&mut conn.timeout, Duration::from_secs(cfg.startup_timeout_seconds.max(1)));
    let hello = json!({
        "protocolVersion": PROTOCOL,
        "capabilities": {},
        "clientInfo": { "name": "opened-ai", "version": env!("CARGO_PKG_VERSION") }
    });
    if let Err(e) = conn.request("initialize", hello).await {
        drop(conn);
        let detail = tokio::time::timeout(Duration::from_secs(2), log).await.ok().and_then(|r| r.ok()).unwrap_or_default();
        return Err(if detail.is_empty() { e } else { format!("{} — {}", e, one_line(&detail, 400)) });
    }
    conn.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await?;
    let mut tools = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let params = if cursor.is_null() { json!({}) } else { json!({ "cursor": cursor }) };
        let page = conn.request("tools/list", params).await?;
        tools.extend(page["tools"].as_array().cloned().unwrap_or_default());
        cursor = page["nextCursor"].clone();
        if cursor.is_null() || tools.len() > 500 {
            break;
        }
    }
    conn.timeout = call_timeout;
    Ok((conn, tools))
}

impl Conn {
    async fn send(&mut self, msg: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("conexión cerrada")?;
        let line = format!("{}\n", msg);
        stdin.write_all(line.as_bytes()).await.map_err(|e| format!("el servidor se cerró: {}", e))?;
        stdin.flush().await.map_err(|e| e.to_string())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        if self.dead {
            return Err("el servidor ya no responde; no lo reintentes".into());
        }
        let limit = self.timeout;
        let result = tokio::time::timeout(limit, self.exchange(method, params)).await;
        match result {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                self.dead = true;
                Err(e)
            }
            // La respuesta tardía se descarta por su id en la siguiente petición
            Err(_) => Err(format!("`{}` no terminó en {} s", method, limit.as_secs())),
        }
    }

    /// `Err` externo = conexión rota; `Err` interno = el servidor rechazó la petición.
    async fn exchange(&mut self, method: &str, params: Value) -> Result<Result<Value, String>, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await?;
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("el servidor terminó".into());
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(asked) = msg["method"].as_str() {
                // Peticiones del servidor al cliente: solo se atiende `ping`
                if !msg["id"].is_null() {
                    let mut reply = json!({ "jsonrpc": "2.0", "id": msg["id"] });
                    if asked == "ping" {
                        reply["result"] = json!({});
                    } else {
                        reply["error"] = json!({ "code": -32601, "message": "no soportado" });
                    }
                    self.send(&reply).await?;
                }
                continue;
            }
            if msg["id"].as_u64() != Some(id) {
                continue;
            }
            if let Some(e) = msg.get("error").filter(|e| !e.is_null()) {
                return Ok(Err(e["message"].as_str().unwrap_or("error desconocido").to_string()));
            }
            return Ok(Ok(msg["result"].clone()));
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // `npx` lanza node y este el navegador: hay que matar el árbol, no solo el primer proceso
        if let Some(pid) = self.child.id() {
            proc::kill_tree(pid);
        }
    }
}

/// Busca el ejecutable en el PATH; en Windows `npx` es en realidad `npx.cmd`.
pub fn resolve_program(name: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(name);
    if direct.components().count() > 1 {
        return direct.is_file().then_some(direct);
    }
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|d| exts.iter().map(move |e| d.join(format!("{}{}", name, e))))
        .find(|p| p.is_file())
}

fn one_line(s: &str, max: usize) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

/// Quita del schema lo que el modelo no necesita: cada token cuenta en ventanas de 8-16K.
fn slim_schema(schema: &Value) -> Value {
    fn walk(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(k, v)| !(k.as_str() == "$schema" || (k.as_str() == "additionalProperties" && v.is_boolean())))
                    .map(|(k, v)| match v.as_str() {
                        Some(s) if k == "description" => (k.clone(), json!(one_line(s, MAX_DESCRIPTION))),
                        _ => (k.clone(), walk(v)),
                    })
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(walk).collect()),
            other => other.clone(),
        }
    }
    if schema.is_object() {
        walk(schema)
    } else {
        json!({ "type": "object", "properties": {} })
    }
}

fn content_text(result: &Value) -> String {
    let parts: Vec<String> = result["content"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| match c["type"].as_str() {
                    Some("text") => c["text"].as_str().unwrap_or("").to_string(),
                    Some("resource") => c["resource"]["text"].as_str().unwrap_or("[recurso binario omitido]").to_string(),
                    Some(other) => format!("[contenido `{}` omitido]", other),
                    None => String::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    let text = parts.join("\n");
    if text.trim().is_empty() && !result["structuredContent"].is_null() {
        return result["structuredContent"].to_string();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_and_schemas_are_reduced_to_what_the_model_needs() {
        assert_eq!(parse_entry("mcp:playwright"), Some(("playwright", None)));
        assert_eq!(parse_entry("mcp:playwright/*"), Some(("playwright", None)));
        assert_eq!(parse_entry("mcp:gh/list_issues"), Some(("gh", Some("list_issues"))));
        assert_eq!(parse_entry("read_file"), None);
        let s = slim_schema(&json!({
            "$schema": "x", "type": "object", "additionalProperties": false,
            "properties": { "url": { "type": "string", "description": "a\n  b" } }, "required": ["url"]
        }));
        assert_eq!(s, json!({ "type": "object", "properties": { "url": { "type": "string", "description": "a b" } }, "required": ["url"] }));
    }

    #[test]
    fn external_tools_ask_unless_read_only_or_approved_in_the_config() {
        use PermissionMode::*;
        assert_eq!(classify(Auto, true, false), Verdict::Allow);
        assert_eq!(classify(Auto, false, true), Verdict::Allow);
        assert!(matches!(classify(Auto, false, false), Verdict::Ask(_)));
        assert!(matches!(classify(Ask, false, true), Verdict::Ask(_)));
        assert!(matches!(classify(AskAll, false, true), Verdict::Ask(_)));
        assert!(matches!(classify(ReadOnly, false, true), Verdict::Deny(_)));
    }
}
