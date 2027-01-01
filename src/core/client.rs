use crate::config::ServerConfig;
use crate::core::text_tools;
use crate::interfaces::tui_hud;
use anyhow::{Context, Result};
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static CALL_COUNTER: AtomicU64 = AtomicU64::new(1);

/// ID único de tool call (los servidores locales a veces omiten `id`; antes se repetía por respuesta).
pub fn next_call_id() -> String {
    format!("call_oai_{}", CALL_COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Error tipado: el prompt excede `n_ctx` del servidor. Los bucles lo capturan para compactar y reintentar.
#[derive(Debug)]
pub struct ContextOverflow(pub String);

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "contexto excedido: {}", self.0)
    }
}
impl std::error::Error for ContextOverflow {}

fn looks_like_context_overflow(body: &str) -> bool {
    let l = body.to_lowercase();
    (l.contains("context") || l.contains("n_ctx") || l.contains("prompt is too long"))
        && (l.contains("exceed") || l.contains("too long") || l.contains("larger than") || l.contains("n_ctx"))
}

/// Parámetros de una llamada a `/chat/completions`.
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ChatMessage],
    pub tools: Option<Vec<Value>>,
    pub temperature: f32,
    pub max_tokens: usize,
    pub strip_thinking: bool,
    pub extra_body: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Razonamiento con el que el modelo llegó a este mensaje. Se le devuelve mientras dura el
    /// turno para que no pierda el hilo entre herramientas (ver `ReasoningWire`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// Cómo devolver el razonamiento a cada modelo: igual que lo emitió. Un modelo que no razona no
/// recibe nada, y si el servidor lo rechaza se deja de enviar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReasoningWire {
    /// `reasoning_content` (llama.cpp, DeepSeek, Qwen, GLM, Kimi…).
    Content,
    /// `reasoning` (Ollama, vLLM reciente, OpenRouter).
    Short,
    /// `<think>…</think>` dentro de `content`: el servidor no separa el razonamiento.
    Inline,
    Rejected,
}

/// Petición escrita por el usuario (o encargo del manager), no un aviso `[…]` del harness.
pub fn is_user_request(m: &ChatMessage) -> bool {
    m.role == "user" && !m.content.as_deref().unwrap_or("").starts_with('[')
}

/// Une mensajes `user` consecutivos (petición + aviso del harness, memoria compactada…): muchas
/// plantillas (Gemma, Mistral…) exigen que los roles se alternen y fallan si no.
fn merge_consecutive_users(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    for m in messages {
        match (out.last_mut(), &m.content) {
            (Some(prev), Some(text)) if prev.role == "user" && m.role == "user" => {
                let joined = prev.content.get_or_insert_with(String::new);
                joined.push_str("\n\n");
                joined.push_str(text);
            }
            _ => out.push(m),
        }
    }
    out
}

/// Quita el razonamiento de los turnos ya cerrados. El turno actual empieza en el último mensaje
/// del usuario; los avisos que inyecta el harness (`[…]`) no abren turno.
pub fn drop_past_reasoning(messages: &mut [ChatMessage]) {
    let turn_start = messages
        .iter()
        .rposition(is_user_request)
        .unwrap_or(0);
    for m in &mut messages[..turn_start] {
        m.reasoning_content = None;
    }
}

fn apply_reasoning_wire(messages: &mut [Value], wire: ReasoningWire) {
    for m in messages.iter_mut().filter_map(Value::as_object_mut) {
        let Some(r) = m.remove("reasoning_content") else { continue };
        match wire {
            ReasoningWire::Content => {
                m.insert("reasoning_content".into(), r);
            }
            ReasoningWire::Short => {
                m.insert("reasoning".into(), r);
            }
            ReasoningWire::Inline => {
                let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                let full = format!("<think>\n{}\n</think>\n\n{}", r.as_str().unwrap_or("").trim(), content);
                m.insert("content".into(), Value::String(full));
            }
            ReasoningWire::Rejected => {}
        }
    }
}

impl ChatMessage {
    /// Turno del asistente tal como hay que guardarlo en el historial.
    pub fn assistant_turn(resp: &LlmResponse, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self {
            content: (tool_calls.is_none() || !resp.content.is_empty()).then(|| resp.content.clone()),
            tool_calls,
            reasoning_content: Some(resp.reasoning.trim()).filter(|r| !r.is_empty()).map(str::to_string),
            ..Self::assistant("")
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn tool_result(call_id: impl Into<String>, tool_name: impl Into<String>, output: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(output.into()),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
            name: Some(tool_name.into()),
            reasoning_content: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_tool_type")]
    pub call_type: String,
    pub function: FunctionCall,
}

fn default_tool_type() -> String {
    "function".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub tokens_per_sec: f64,
    pub elapsed_ms: u128,
    /// `stop`, `tool_calls`, `length`… (`length` = respuesta truncada por `max_tokens`).
    pub finish_reason: String,
    /// Tiempos de prefill/caché/generación de llama-server (vacío en otros backends).
    pub timings: ServerTimings,
    /// Milisegundos hasta el primer token del stream (`None` si la respuesta no fue streaming).
    pub first_token_ms: Option<u128>,
}

/// Bloque `timings` de llama-server. Ollama y LM Studio no lo envían: todo queda en `None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ServerTimings {
    /// Tokens del prompt evaluados en esta llamada (los que la caché KV no cubría).
    pub prompt_n: Option<usize>,
    pub prompt_ms: Option<f64>,
    /// Tokens del prompt reutilizados desde la caché KV (0 = reprocesado completo).
    pub cache_n: Option<usize>,
    pub predicted_n: Option<usize>,
    pub predicted_ms: Option<f64>,
}

impl ServerTimings {
    pub fn from_value(t: &Value) -> Option<Self> {
        if !t.is_object() {
            return None;
        }
        let n = |k: &str| t[k].as_u64().map(|v| v as usize);
        let ms = |k: &str| t[k].as_f64().filter(|v| v.is_finite() && *v >= 0.0);
        let parsed = Self {
            prompt_n: n("prompt_n"),
            prompt_ms: ms("prompt_ms"),
            cache_n: n("cache_n"),
            predicted_n: n("predicted_n"),
            predicted_ms: ms("predicted_ms"),
        };
        (parsed != Self::default()).then_some(parsed)
    }

    /// Sobrescribe con los campos presentes en `newer` (el último chunk del stream manda).
    pub fn merge(&mut self, newer: Self) {
        self.prompt_n = newer.prompt_n.or(self.prompt_n);
        self.prompt_ms = newer.prompt_ms.or(self.prompt_ms);
        self.cache_n = newer.cache_n.or(self.cache_n);
        self.predicted_n = newer.predicted_n.or(self.predicted_n);
        self.predicted_ms = newer.predicted_ms.or(self.predicted_ms);
    }

    /// Velocidad de prefill (tokens/s) de los tokens realmente evaluados.
    #[allow(dead_code)] // la consume `oai bench` (etapa de velocidad)
    pub fn prompt_per_second(&self) -> Option<f64> {
        match (self.prompt_n, self.prompt_ms) {
            (Some(n), Some(ms)) if n > 0 && ms > 0.0 => Some(n as f64 * 1000.0 / ms),
            _ => None,
        }
    }
}

pub struct LlamaClient {
    http: Client,
    cfg: ServerConfig,
    think_regex: Regex,
    n_ctx_cache: Mutex<HashMap<String, Option<usize>>>,
    reasoning_wire: Mutex<HashMap<String, ReasoningWire>>,
    /// Modelos cuyas herramientas no puede llevar el servidor: hay que explicárselas como texto.
    text_tools: Mutex<HashMap<String, Option<text_tools::Style>>>,
}

impl LlamaClient {
    pub fn new(cfg: ServerConfig) -> Result<Self> {
        // Sin timeout global: el streaming largo se controla con timeout de primer token
        // y de inactividad entre chunks (una generación sana de 15 min no se corta).
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let think_regex = Regex::new(r"(?s)<think>.*?</think>\s*")?;
        Ok(Self {
            http,
            cfg,
            think_regex,
            n_ctx_cache: Mutex::new(HashMap::new()),
            reasoning_wire: Mutex::new(HashMap::new()),
            text_tools: Mutex::new(HashMap::new()),
        })
    }

    /// Elimina bloques <think>...</think> de mensajes pasados para ahorrar KV Cache
    pub fn strip_thinking(&self, text: &str) -> String {
        self.think_regex.replace_all(text, "").trim().to_string()
    }

    /// Prepara los mensajes podando cualquier bloque <think> histórico (si `strip_thinking`
    /// es true) y garantizando que todo `tool_calls[].function.arguments` contenga JSON válido
    /// para evitar HTTP 500 en plantillas `--jinja` de llama-server.
    pub fn sanitize_history(&self, messages: &[ChatMessage], strip_thinking: bool) -> Vec<ChatMessage> {
        repair_tool_pairs(messages)
            .iter()
            .map(|m| {
                let mut clean = m.clone();
                if clean.role == "assistant" {
                    if strip_thinking {
                        if let Some(ref c) = clean.content {
                            clean.content = Some(self.strip_thinking(c));
                        }
                    }
                    if let Some(ref tcs) = clean.tool_calls {
                        clean.tool_calls = Some(sanitize_tool_calls_for_storage(tcs));
                    }
                }
                clean
            })
            .collect()
    }

    /// Extrae bloques <think>...</think> de `raw_content` en caso de que el servidor
    /// no los haya separado en `reasoning_content`.
    fn extract_inline_thinking(&self, raw: &str) -> String {
        let mut collected = Vec::new();
        for mat in self.think_regex.find_iter(raw) {
            let s = mat.as_str().trim();
            let inner = s
                .strip_prefix("<think>")
                .unwrap_or(s)
                .trim_end()
                .strip_suffix("</think>")
                .unwrap_or(s)
                .trim();
            if !inner.is_empty() {
                collected.push(inner.to_string());
            }
        }
        collected.join("\n")
    }

    /// Razonamiento de la respuesta, venga en el campo que venga; anota el formato del modelo.
    fn pick_reasoning(&self, model: &str, content: String, short: String, raw: &str) -> String {
        let (wire, text) = if !content.trim().is_empty() {
            (ReasoningWire::Content, content)
        } else if !short.trim().is_empty() {
            (ReasoningWire::Short, short)
        } else {
            (ReasoningWire::Inline, self.extract_inline_thinking(raw))
        };
        if !text.trim().is_empty() {
            self.set_wire(model, wire);
        }
        text
    }

    /// Envía una petición de chat con Streaming SSE (`stream: true`) con:
    /// - reintentos con backoff ante errores transitorios (conexión, 429, 5xx del hot-swap),
    /// - timeout hasta el primer chunk (`timeout_seconds`) y de inactividad entre chunks,
    /// - error tipado [`ContextOverflow`] cuando el prompt excede `n_ctx`.
    pub async fn chat(&self, req: ChatRequest<'_>) -> Result<LlmResponse> {
        let mut clean_messages = self.sanitize_history(req.messages, req.strip_thinking);
        if req.strip_thinking {
            drop_past_reasoning(&mut clean_messages);
        }
        let mut tools = req.tools.unwrap_or_default();
        let as_text = if tools.is_empty() { None } else { self.text_style(req.model).await };
        let mut text_tools = Vec::new();
        if let Some(style) = as_text {
            clean_messages = text_tools::as_text(clean_messages, &tools, style);
            text_tools = std::mem::take(&mut tools);
        } else if tools.is_empty() {
            clean_messages = text_tools::without_calls(clean_messages);
        }
        let clean_messages = merge_consecutive_users(clean_messages);
        let has_reasoning = clean_messages.iter().any(|m| m.reasoning_content.is_some());
        let wire = self.wire_for(req.model);
        let wire_messages = |w: ReasoningWire| -> Result<Value> {
            let mut v: Vec<Value> = clean_messages.iter().map(serde_json::to_value).collect::<std::result::Result<_, _>>()?;
            apply_reasoning_wire(&mut v, w);
            Ok(Value::Array(v))
        };
        let url = format!("{}/chat/completions", self.cfg.base_url.trim_end_matches('/'));

        let mut payload = json!({
            "model": req.model,
            "messages": wire_messages(wire)?,
            "temperature": req.temperature,
            "max_tokens": req.max_tokens,
            "top_p": 0.9,
            "stream": true,
            "stream_options": { "include_usage": true },
            "timings_per_token": true,
        });
        if !tools.is_empty() {
            payload["tools"] = Value::Array(tools);
        }
        if let Some(Value::Object(extra)) = req.extra_body {
            for (k, v) in extra {
                payload[k] = v;
            }
        }

        let answer = match self.chat_with_retries(&url, &payload, req.model).await {
            // Hay APIs que no admiten razonamiento en el historial: se reintenta sin él y, si era
            // esa la causa, no se vuelve a enviar a ese modelo.
            Err(e) if has_reasoning && wire != ReasoningWire::Rejected && e.downcast_ref::<BadRequest>().is_some() => {
                payload["messages"] = wire_messages(ReasoningWire::Rejected)?;
                match self.chat_with_retries(&url, &payload, req.model).await {
                    Ok(r) => {
                        self.set_wire(req.model, ReasoningWire::Rejected);
                        Ok(r)
                    }
                    Err(_) => Err(e),
                }
            }
            other => other,
        };
        let mut answer = answer?;
        if as_text.is_some() && answer.tool_calls.is_empty() {
            if let Some((before, call)) = text_tools::first_call(&answer.content, &text_tools) {
                answer.content = before;
                answer.tool_calls = vec![call];
                answer.finish_reason = "tool_calls".into();
            }
        }
        Ok(answer)
    }

    /// Cómo explicarle las herramientas como texto, si el servidor deja ver el prompt y se nota que no puede
    /// llevarlas él. Ante la duda, `None`.
    async fn text_style(&self, model: &str) -> Option<text_tools::Style> {
        if let Some(v) = self.text_tools.lock().unwrap().get(model) {
            return *v;
        }
        let shown = self.post_root_json("/apply-template", &text_tools::probe_request(model), Duration::from_secs(15)).await;
        let style = shown.ok().and_then(|v| text_tools::style_for(v["prompt"].as_str()?));
        self.text_tools.lock().unwrap().insert(model.to_string(), style);
        style
    }

    fn wire_for(&self, model: &str) -> ReasoningWire {
        self.reasoning_wire.lock().unwrap().get(model).copied().unwrap_or(ReasoningWire::Content)
    }

    /// Recuerda el formato del modelo. Un rechazo es definitivo durante el proceso.
    fn set_wire(&self, model: &str, wire: ReasoningWire) {
        let mut map = self.reasoning_wire.lock().unwrap();
        if map.get(model) != Some(&ReasoningWire::Rejected) {
            map.insert(model.to_string(), wire);
        }
    }

    async fn chat_with_retries(&self, url: &str, payload: &Value, model: &str) -> Result<LlmResponse> {
        let attempts = self.cfg.max_retries.max(1);
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..attempts {
            if attempt > 0 {
                let wait = Duration::from_millis(1500 * (1u64 << (attempt - 1).min(4)));
                tui_hud::set_activity(format!(
                    "⏳ Reintentando LLM ({}/{}) en {:.1}s…",
                    attempt + 1,
                    attempts,
                    wait.as_secs_f64()
                ));
                tokio::time::sleep(wait).await;
            }
            match self.chat_once(url, payload, model).await {
                Ok(r) => return Ok(r),
                Err(e) => {
                    if e.downcast_ref::<Transient>().is_none() {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("fallo desconocido llamando a {}", url)))
    }

    async fn chat_once(&self, url: &str, payload: &Value, model: &str) -> Result<LlmResponse> {
        let t0 = Instant::now();
        let builder = self.authed(self.http.post(url)).json(payload);
        let first_timeout = Duration::from_secs(self.cfg.timeout_seconds.max(5));
        let idle_timeout = Duration::from_secs(self.cfg.stream_idle_timeout_seconds.max(5));

        let mut resp = match tokio::time::timeout(first_timeout, builder.send()).await {
            Err(_) => return Err(Transient(format!("timeout esperando respuesta de {}", url)).into()),
            Ok(Err(e)) => {
                if e.is_connect() || e.is_timeout() || e.is_request() {
                    return Err(Transient(format!("error conectando a {}: {}", url, e)).into());
                }
                return Err(anyhow::anyhow!("error HTTP con {}: {}", url, e));
            }
            Ok(Ok(r)) => r,
        };

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            let short: String = body_text.chars().take(600).collect();
            if looks_like_context_overflow(&body_text) {
                return Err(ContextOverflow(short).into());
            }
            let code = status.as_u16();
            if code == 429 || code == 408 || (500..=504).contains(&code) {
                return Err(Transient(format!("HTTP {} desde {}: {}", status, url, short)).into());
            }
            let msg = format!("HTTP {} desde {}: {}", status, url, short);
            if code == 400 || code == 422 {
                return Err(BadRequest(msg).into());
            }
            anyhow::bail!(msg);
        }

        // Fallback si el endpoint respondió JSON no-streaming
        if content_type.contains("application/json") && !content_type.contains("text/event-stream") {
            let body_text = resp.text().await?;
            return self.parse_non_streaming_response(&body_text, t0.elapsed().as_millis(), model);
        }

        let mut acc = StreamAcc::default();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut last_ping = Instant::now();
        let mut got_first = false;
        let mut first_token_ms: Option<u128> = None;

        loop {
            let wait = if got_first { idle_timeout } else { first_timeout };
            let chunk = match tokio::time::timeout(wait, resp.chunk()).await {
                Err(_) => {
                    return Err(Transient(format!(
                        "sin datos del servidor durante {}s (stream inactivo)",
                        wait.as_secs()
                    ))
                    .into())
                }
                Ok(Err(e)) => return Err(Transient(format!("stream interrumpido: {}", e)).into()),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(c))) => c,
            };
            got_first = true;
            line_buf.extend_from_slice(&chunk);
            while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&raw_line).trim().to_string();
                acc.consume_line(&line);
                if first_token_ms.is_none() && (acc.streamed_chunks > 0 || !acc.tool_acc.is_empty()) {
                    first_token_ms = Some(t0.elapsed().as_millis());
                }
                if last_ping.elapsed() >= Duration::from_millis(250) {
                    let secs = t0.elapsed().as_secs_f64().max(0.05);
                    let live_tps = if acc.tokens_per_sec > 0.0 {
                        acc.tokens_per_sec
                    } else {
                        acc.streamed_chunks as f64 / secs
                    };
                    tui_hud::set_streaming_progress(acc.streamed_chunks, live_tps);
                    last_ping = Instant::now();
                }
            }
        }
        // Cola sin \n final
        if !line_buf.is_empty() {
            let line = String::from_utf8_lossy(&line_buf).trim().to_string();
            acc.consume_line(&line);
        }

        let elapsed_ms = t0.elapsed().as_millis();
        let reasoning = self.pick_reasoning(model, acc.reasoning, acc.reasoning_short, &acc.raw_content);
        let clean_content = self.strip_thinking(&acc.raw_content);

        let tool_calls: Vec<ToolCall> = acc
            .tool_acc
            .into_values()
            .filter(|(_, _, name, _)| !name.is_empty())
            .map(|(id, call_type, name, arguments)| ToolCall {
                id: if id.is_empty() { next_call_id() } else { id },
                call_type,
                function: FunctionCall { name, arguments },
            })
            .collect();

        let mut completion_tokens = acc.completion_tokens;
        if completion_tokens == 0 {
            completion_tokens = acc.streamed_chunks;
        }
        let mut tokens_per_sec = acc.tokens_per_sec;
        if tokens_per_sec == 0.0 && elapsed_ms > 0 {
            tokens_per_sec = (completion_tokens as f64) / (elapsed_ms as f64 / 1000.0);
        }

        Ok(LlmResponse {
            content: clean_content,
            reasoning,
            tool_calls,
            prompt_tokens: acc.prompt_tokens,
            completion_tokens,
            tokens_per_sec,
            elapsed_ms,
            finish_reason: acc.finish_reason,
            timings: acc.timings,
            first_token_ms,
        })
    }

    fn parse_non_streaming_response(&self, body_text: &str, elapsed_ms: u128, model: &str) -> Result<LlmResponse> {
        let data: Value = serde_json::from_str(body_text)
            .with_context(|| "Respuesta JSON inválida desde llama-server")?;

        let choice = &data["choices"][0];
        let msg = &choice["message"];

        let raw_content = msg["content"].as_str().unwrap_or("").to_string();
        let field = |k: &str| msg[k].as_str().unwrap_or("").to_string();
        let reasoning = self.pick_reasoning(model, field("reasoning_content"), field("reasoning"), &raw_content);
        let clean_content = self.strip_thinking(&raw_content);

        let mut tool_calls: Vec<ToolCall> = Vec::new();
        if let Some(tc_arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tc_arr {
                let mut tc = tc.clone();
                if tc["id"].as_str().map(|s| s.is_empty()).unwrap_or(true) {
                    tc["id"] = Value::String(next_call_id());
                }
                // Algunos servidores devuelven `arguments` como objeto en vez de string
                if tc["function"]["arguments"].is_object() {
                    tc["function"]["arguments"] = Value::String(tc["function"]["arguments"].to_string());
                }
                if let Ok(parsed) = serde_json::from_value::<ToolCall>(tc) {
                    tool_calls.push(parsed);
                }
            }
        }
        let finish_reason = choice["finish_reason"].as_str().unwrap_or("").to_string();

        let prompt_tokens = data["usage"]["prompt_tokens"].as_u64().unwrap_or(0) as usize;
        let completion_tokens = data["usage"]["completion_tokens"].as_u64().unwrap_or(0) as usize;
        let mut tokens_per_sec = data["timings"]["predicted_per_second"].as_f64().unwrap_or(0.0);
        if tokens_per_sec == 0.0 && elapsed_ms > 0 {
            tokens_per_sec = (completion_tokens as f64) / (elapsed_ms as f64 / 1000.0);
        }

        Ok(LlmResponse {
            content: clean_content,
            reasoning,
            tool_calls,
            prompt_tokens,
            completion_tokens,
            tokens_per_sec,
            elapsed_ms,
            finish_reason,
            timings: ServerTimings::from_value(&data["timings"]).unwrap_or_default(),
            first_token_ms: None,
        })
    }

    /// Guarda el estado de la KV Cache del slot 0 (ej. antes de ejecutar un subagente).
    /// Soporta el proxy `/upstream/<model>/slots/<id>` de `llama-swap`, `/slots/<id>` directo y
    /// el Router Mode de llama-server (que exige `"model"` en el body).
    pub async fn save_slot(&self, model: &str, slot_id: usize, filename: &str) -> SlotOutcome {
        if !self.cfg.enable_slot_caching {
            return SlotOutcome::Skipped;
        }
        if let Ok(running) = self.running_models().await {
            if !running.is_empty()
                && !running
                    .iter()
                    .any(|(m, state)| m == model && state == "ready")
            {
                return SlotOutcome::Skipped;
            }
        }
        self.slot_action(model, slot_id, filename, "save", Duration::from_secs(30)).await
    }

    /// Restaura el estado de la KV Cache del slot 0 (ej. al volver al TI Manager).
    pub async fn restore_slot(&self, model: &str, slot_id: usize, filename: &str) -> SlotOutcome {
        if !self.cfg.enable_slot_caching {
            return SlotOutcome::Skipped;
        }
        // Restaurar lee del disco: en equipos lentos (HDD, portátiles) puede tardar
        let restore_timeout = Duration::from_secs(self.cfg.timeout_seconds.max(180));
        self.slot_action(model, slot_id, filename, "restore", restore_timeout).await
    }

    async fn slot_action(&self, model: &str, slot_id: usize, filename: &str, action: &str, timeout: Duration) -> SlotOutcome {
        // `model` en el body: llama-server en Router Mode lo usa para elegir el proceso hijo;
        // llama-server directo y llama-swap ignoran el campo.
        let payload = json!({ "filename": filename, "model": model });
        let upstream_url = format!(
            "{}/upstream/{}/slots/{}?action={}",
            self.server_root_url(),
            model,
            slot_id,
            action
        );
        if let Ok(resp) = self
            .authed(self.http.post(&upstream_url))
            .json(&payload)
            .timeout(timeout)
            .send()
            .await
        {
            let status = resp.status();
            if status.is_success() {
                return SlotOutcome::Done;
            }
            if status.as_u16() != 404 {
                return SlotOutcome::Failed(format!("HTTP {} en {}", status.as_u16(), upstream_url));
            }
        }
        let direct_url = format!(
            "{}/{}?action={}",
            self.cfg.slots_url.trim_end_matches('/'),
            slot_id,
            action
        );
        match self
            .authed(self.http.post(&direct_url))
            .json(&payload)
            .timeout(timeout)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => SlotOutcome::Done,
            Ok(resp) => {
                let status = resp.status().as_u16();
                let body: String = resp.text().await.unwrap_or_default().chars().take(160).collect();
                SlotOutcome::Failed(format!("HTTP {} en {} {}", status, direct_url, body.trim()))
            }
            Err(e) => SlotOutcome::Failed(format!("{}: {}", direct_url, e)),
        }
    }

    /// Verifica qué modelos están registrados en llama-swap
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = format!("{}/models", self.cfg.base_url.trim_end_matches('/'));
        let resp = self
            .authed(self.http.get(&url))
            .timeout(Duration::from_secs(5))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("HTTP {} en {}", resp.status(), url);
        }
        let val: Value = resp.json().await?;
        let mut models = Vec::new();
        if let Some(arr) = val["data"].as_array() {
            for item in arr {
                if let Some(id) = item["id"].as_str() {
                    models.push(id.to_string());
                }
            }
        }
        Ok(models)
    }

    fn authed(&self, b: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.cfg.api_key.trim().is_empty() {
            b
        } else {
            b.bearer_auth(self.cfg.api_key.trim())
        }
    }

    /// `n_ctx` real del modelo con caché (se consulta una sola vez por modelo).
    pub async fn cached_context_size(&self, model: &str) -> Option<usize> {
        if let Ok(g) = self.n_ctx_cache.lock() {
            if let Some(v) = g.get(model) {
                return *v;
            }
        }
        let v = self.model_context_size(model).await;
        if let Ok(mut g) = self.n_ctx_cache.lock() {
            g.insert(model.to_string(), v);
        }
        v
    }

    pub fn server_root_url(&self) -> String {
        let trimmed = self.cfg.base_url.trim_end_matches('/');
        trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string()
    }

    /// GET a una ruta de la raíz del servidor (`/props`, `/api/tags`…) con la API key configurada.
    pub async fn get_root_json(&self, path: &str, timeout: Duration) -> Result<Value> {
        let url = format!("{}{}", self.server_root_url(), path);
        let resp = self.authed(self.http.get(&url)).timeout(timeout).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("HTTP {} en {}", resp.status(), url);
        }
        Ok(resp.json().await?)
    }

    /// POST JSON a una ruta de la raíz del servidor (p. ej. `/models/load` del Router Mode).
    pub async fn post_root_json(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value> {
        let url = format!("{}{}", self.server_root_url(), path);
        let resp = self.authed(self.http.post(&url)).json(body).timeout(timeout).send().await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let short: String = text.chars().take(400).collect();
            anyhow::bail!("HTTP {} en {}: {}", status, url, short);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Consulta `/running` en llama-swap y devuelve pares `(modelo, estado)`.
    pub async fn running_models(&self) -> Result<Vec<(String, String)>> {
        let url = format!("{}/running", self.server_root_url());
        let resp = self
            .authed(self.http.get(&url))
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let val: Value = resp.json().await?;
        Ok(parse_running_models_json(&val))
    }

    /// Dispara el hot-swap en llama-swap sin tocar slots KV usando `/upstream/<modelo>/health`.
    /// Devuelve `Ok(true)` si tuvo que cargar/swappear el modelo, `Ok(false)` si ya estaba listo
    /// o si el servidor no expone proxy llama-swap (ej. llama-server directo).
    pub async fn ensure_model_loaded(&self, model: &str) -> Result<bool> {
        if let Ok(running) = self.running_models().await {
            if running
                .iter()
                .any(|(m, state)| m == model && state == "ready")
            {
                return Ok(false);
            }
        }

        let url = format!("{}/upstream/{}/health", self.server_root_url(), model);
        let resp = self
            .authed(self.http.get(&url))
            .timeout(Duration::from_secs(self.cfg.timeout_seconds))
            .send()
            .await
            .with_context(|| format!("Error precargando `{}` en {}", model, url))?;

        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(false);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("HTTP {} precargando `{}`: {}", status, model, body);
        }
        Ok(true)
    }

    /// Consulta `/upstream/<modelo>/props` (y `/props` como fallback) para leer el `n_ctx` real del servidor.
    pub async fn model_context_size(&self, model: &str) -> Option<usize> {
        let root = self.server_root_url();
        // llama-swap (`/upstream`), Router Mode de llama-server (`/props?model=`, que elige el
        // proceso hijo) y llama-server directo (`/props`, ignora la query).
        for (url, query) in [
            (format!("{}/upstream/{}/props", root, model), None),
            (format!("{}/props", root), Some(model)),
            (format!("{}/props", root), None),
        ] {
            let mut req = self.http.get(&url);
            if let Some(m) = query {
                req = req.query(&[("model", m)]);
            }
            let Ok(resp) = self
                .authed(req)
                .timeout(Duration::from_secs(3))
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            if let Ok(val) = resp.json::<Value>().await {
                if let Some(n_ctx) = parse_props_n_ctx(&val) {
                    return Some(n_ctx);
                }
            }
        }
        None
    }
}

/// Resultado de guardar/restaurar el slot KV del manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotOutcome {
    Done,
    /// Caché desactivada o modelo aún no cargado: no había nada que hacer.
    Skipped,
    /// El backend rechazó la acción o no la soporta (sin `--slot-save-path`, Router Mode antiguo…).
    Failed(String),
}

impl SlotOutcome {
    pub fn is_done(&self) -> bool {
        matches!(self, SlotOutcome::Done)
    }
}

/// Acumulador del streaming SSE de `/chat/completions`.
#[derive(Default)]
struct StreamAcc {
    raw_content: String,
    reasoning: String,
    /// Campo `reasoning` (algunos servidores mandan el mismo texto en los dos).
    reasoning_short: String,
    tool_acc: BTreeMap<usize, (String, String, String, String)>,
    prompt_tokens: usize,
    completion_tokens: usize,
    tokens_per_sec: f64,
    finish_reason: String,
    streamed_chunks: usize,
    timings: ServerTimings,
}

impl StreamAcc {
    fn consume_line(&mut self, line: &str) {
        let Some(data_str) = line.strip_prefix("data:").map(str::trim) else {
            return;
        };
        if data_str.is_empty() || data_str == "[DONE]" {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(data_str) else {
            return;
        };
        if let Some(usage) = val.get("usage") {
            if let Some(pt) = usage["prompt_tokens"].as_u64() {
                self.prompt_tokens = pt as usize;
            }
            if let Some(ct) = usage["completion_tokens"].as_u64() {
                self.completion_tokens = ct as usize;
            }
        }
        if let Some(tps) = val["timings"]["predicted_per_second"].as_f64() {
            if tps > 0.0 {
                self.tokens_per_sec = tps;
            }
        }
        if let Some(t) = val.get("timings").and_then(ServerTimings::from_value) {
            self.timings.merge(t);
        }
        if let Some(fr) = val["choices"][0]["finish_reason"].as_str() {
            if !fr.is_empty() {
                self.finish_reason = fr.to_string();
            }
        }
        let Some(delta) = val["choices"][0].get("delta") else {
            return;
        };
        if let Some(rc) = delta["reasoning_content"].as_str() {
            self.reasoning.push_str(rc);
            self.streamed_chunks += 1;
        } else if let Some(rc) = delta["reasoning"].as_str() {
            self.reasoning_short.push_str(rc);
            self.streamed_chunks += 1;
        }
        if let Some(c) = delta["content"].as_str() {
            self.raw_content.push_str(c);
            self.streamed_chunks += 1;
        }
        if let Some(tc_arr) = delta["tool_calls"].as_array() {
            for tc in tc_arr {
                let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                let entry = self.tool_acc.entry(idx).or_insert_with(|| {
                    (String::new(), "function".to_string(), String::new(), String::new())
                });
                if let Some(id) = tc["id"].as_str() {
                    if !id.is_empty() {
                        entry.0 = id.to_string();
                    }
                }
                if let Some(tp) = tc["type"].as_str() {
                    if !tp.is_empty() {
                        entry.1 = tp.to_string();
                    }
                }
                if let Some(fn_obj) = tc.get("function") {
                    if let Some(name) = fn_obj["name"].as_str() {
                        entry.2.push_str(name);
                    }
                    if let Some(args) = fn_obj["arguments"].as_str() {
                        entry.3.push_str(args);
                        self.streamed_chunks += 1;
                    }
                }
            }
        }
    }
}

/// Petición rechazada (400/422): repetirla igual no sirve.
#[derive(Debug)]
struct BadRequest(String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for BadRequest {}

/// Error reintentable (conexión, timeout, 429/5xx).
#[derive(Debug)]
struct Transient(String);

impl std::fmt::Display for Transient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for Transient {}

/// Garantiza que cada `assistant.tool_calls[i].id` tenga su mensaje `tool` y elimina mensajes
/// `tool` huérfanos. Necesario tras cancelar con Ctrl+C, abortos de MCP/ACP o sesiones
/// restauradas: las plantillas `--jinja` devuelven HTTP 500 ante pares incompletos.
pub fn repair_tool_pairs(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        if m.role == "tool" {
            // Huérfano: no pertenece al bloque de un assistant con tool_calls
            i += 1;
            continue;
        }
        out.push(m.clone());
        i += 1;
        let Some(calls) = m
            .tool_calls
            .as_ref()
            .filter(|c| !c.is_empty() && m.role == "assistant")
        else {
            continue;
        };
        let expected: Vec<(String, String)> = calls
            .iter()
            .map(|c| (c.id.clone(), c.function.name.clone()))
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        while i < messages.len() && messages[i].role == "tool" {
            let t = &messages[i];
            let id = t.tool_call_id.clone().unwrap_or_default();
            if expected.iter().any(|(e, _)| *e == id) && seen.insert(id) {
                out.push(t.clone());
            }
            i += 1;
        }
        for (id, name) in expected {
            if !seen.contains(&id) {
                out.push(ChatMessage::tool_result(
                    id,
                    name,
                    "[CANCELADO]: la herramienta no llegó a ejecutarse (interrupción). Reevalúa si sigue siendo necesaria.",
                ));
            }
        }
    }
    out
}

pub const INVALID_TOOL_ARGS_MARKER: &str = r#"{"_invalid_truncated_json":true}"#;

/// Valida que los argumentos de una llamada a herramienta formen un objeto JSON válido.
/// Evita que respuestas truncadas por `max_tokens` o bucles de repetición ejecuten tools
/// con valores vacíos o corrompan plantillas `--jinja` en turnos posteriores.
pub fn parse_valid_tool_args(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(
            "[ERROR ARGUMENTOS INVÁLIDOS]: `arguments` debe ser un objeto JSON válido. Vuelve a emitir la llamada completa y concisa.".to_string(),
        ),
        Err(e) => Err(format!(
            "[ERROR ARGUMENTOS TRUNCADOS/INVÁLIDOS]: El JSON de `arguments` quedó incompleto o inválido ({}). Probablemente alcanzaste `max_tokens` o entraste en repetición. Reenvía una llamada más corta; si era un archivo, escríbelo por partes con `write_file` y `append_file`.",
            e
        )),
    }
}

/// Devuelve una copia de `tool_calls` donde cualquier `arguments` inválido/truncado
/// se reemplaza por un objeto JSON seguro (`INVALID_TOOL_ARGS_MARKER`) antes de persistir
/// o reenviar al servidor `--jinja`.
pub fn sanitize_tool_calls_for_storage(tool_calls: &[ToolCall]) -> Vec<ToolCall> {
    tool_calls
        .iter()
        .map(|tc| {
            let mut copy = tc.clone();
            if parse_valid_tool_args(&copy.function.arguments).is_err() {
                copy.function.arguments = INVALID_TOOL_ARGS_MARKER.to_string();
            }
            copy
        })
        .collect()
}

fn parse_props_n_ctx(val: &Value) -> Option<usize> {
    val["n_ctx"]
        .as_u64()
        .or_else(|| val["default_generation_settings"]["n_ctx"].as_u64())
        .map(|n| n as usize)
        .filter(|&n| n > 0)
}

fn parse_running_models_json(val: &Value) -> Vec<(String, String)> {
    val["running"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let m = item["model"].as_str()?;
                    let st = item["state"].as_str().unwrap_or("unknown");
                    Some((m.to_string(), st.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_running_models_extracts_model_and_state() {
        let sample = json!({
            "running": [
                { "model": "qwen38-uncensored", "state": "ready" },
                { "model": "qwen38-distill", "state": "stopping" }
            ]
        });
        let parsed = parse_running_models_json(&sample);
        assert_eq!(
            parsed,
            vec![
                ("qwen38-uncensored".to_string(), "ready".to_string()),
                ("qwen38-distill".to_string(), "stopping".to_string()),
            ]
        );
    }

    #[test]
    fn server_root_url_strips_v1_suffix() {
        let cfg = ServerConfig {
            base_url: "http://127.0.0.1:8080/v1/".to_string(),
            ..Default::default()
        };
        let client = LlamaClient::new(cfg).expect("client");
        assert_eq!(client.server_root_url(), "http://127.0.0.1:8080");
    }

    #[test]
    fn parse_props_n_ctx_reads_root_and_default_settings() {
        let root_props = json!({ "n_ctx": 49152 });
        assert_eq!(parse_props_n_ctx(&root_props), Some(49152));

        let nested_props = json!({ "default_generation_settings": { "n_ctx": 32768 } });
        assert_eq!(parse_props_n_ctx(&nested_props), Some(32768));

        let empty = json!({});
        assert_eq!(parse_props_n_ctx(&empty), None);
    }

    #[test]
    fn sanitize_history_repairs_truncated_tool_call_json_even_without_think_strip() {
        let cfg = ServerConfig::default();
        let client = LlamaClient::new(cfg).expect("client");
        assert!(parse_valid_tool_args(r#"{"agent_name":"semi_sr_dev","task_brief":"use axum::"#).is_err());
        assert!(parse_valid_tool_args(r#"{"agent_name":"semi_sr_dev","task_brief":"ok"}"#).is_ok());

        let broken_msg = ChatMessage {
            role: "assistant".to_string(),
            content: Some("<think>reasoning</think>ok".to_string()),
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "delegate_subagent".to_string(),
                    arguments: r#"{"agent_name":"semi_sr_dev","task_brief":"use axum::"#.to_string(),
                },
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };

        let sanitized = client.sanitize_history(&[broken_msg], false);
        let args = &sanitized[0].tool_calls.as_ref().unwrap()[0].function.arguments;
        assert_eq!(args, INVALID_TOOL_ARGS_MARKER);
        assert!(serde_json::from_str::<Value>(args).is_ok());
    }

    #[test]
    fn repair_tool_pairs_fills_cancelled_and_drops_orphans() {
        let call = |id: &str| ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: "read_file".to_string(),
                arguments: "{}".to_string(),
            },
        };
        let msgs = vec![
            ChatMessage::system("s"),
            ChatMessage::tool_result("orphan", "read_file", "x"),
            ChatMessage::user("u"),
            ChatMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![call("a"), call("b")]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            ChatMessage::tool_result("a", "read_file", "ok"),
        ];
        let fixed = repair_tool_pairs(&msgs);
        let roles: Vec<&str> = fixed.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "tool"]);
        assert_eq!(fixed[4].tool_call_id.as_deref(), Some("b"));
        assert!(fixed[4].content.as_deref().unwrap().contains("CANCELADO"));
    }

    #[test]
    fn detects_context_overflow_bodies() {
        assert!(looks_like_context_overflow(
            r#"{"error":{"message":"the request exceeds the available context size"}}"#
        ));
        assert!(looks_like_context_overflow("prompt is too long: n_ctx 32768"));
        assert!(!looks_like_context_overflow("model not found"));
    }

    #[test]
    fn stream_accumulator_keeps_last_llama_server_timings() {
        let mut acc = StreamAcc::default();
        // Con `timings_per_token` cada chunk trae tiempos parciales; el último manda.
        acc.consume_line(r#"data: {"choices":[{"delta":{"content":"a"}}],"timings":{"prompt_n":12,"prompt_ms":40.0,"cache_n":900,"predicted_n":1,"predicted_ms":5.0}}"#);
        acc.consume_line(r#"data: {"choices":[{"delta":{"content":"b"}}],"timings":{"prompt_n":12,"prompt_ms":40.0,"cache_n":900,"predicted_n":2,"predicted_ms":11.0,"predicted_per_second":181.8}}"#);
        assert_eq!(acc.timings.prompt_n, Some(12));
        assert_eq!(acc.timings.cache_n, Some(900));
        assert_eq!(acc.timings.predicted_n, Some(2));
        assert_eq!(acc.timings.predicted_ms, Some(11.0));
        assert_eq!(acc.timings.prompt_per_second(), Some(300.0));
    }

    #[test]
    fn timings_absent_or_empty_in_other_backends() {
        let mut acc = StreamAcc::default();
        acc.consume_line(r#"data: {"choices":[{"delta":{"content":"hola"}}]}"#);
        acc.consume_line(r#"data: {"choices":[],"timings":{}}"#);
        assert_eq!(acc.timings, ServerTimings::default());
        assert_eq!(ServerTimings::from_value(&serde_json::json!(null)), None);
        assert_eq!(acc.timings.prompt_per_second(), None);
    }

    #[test]
    fn stream_accumulator_parses_tool_calls_and_finish_reason() {
        let mut acc = StreamAcc::default();
        acc.consume_line(r#"data: {"choices":[{"delta":{"reasoning_content":"pienso"}}]}"#);
        acc.consume_line(r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"x1","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}"#);
        acc.consume_line(r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]}}]}"#);
        acc.consume_line(r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#);
        acc.consume_line("data: [DONE]");
        assert_eq!(acc.reasoning, "pienso");
        assert_eq!(acc.finish_reason, "tool_calls");
        assert_eq!(acc.prompt_tokens, 10);
        let (id, _, name, args) = acc.tool_acc.get(&0).unwrap();
        assert_eq!((id.as_str(), name.as_str(), args.as_str()), ("x1", "read_file", r#"{"path":"a"}"#));
    }
}
