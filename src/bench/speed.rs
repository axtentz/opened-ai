//! Etapa 1: carga y velocidad real de cada modelo con el prompt real de un agente.
//!
//! Tres peticiones por modelo:
//! 1. calentamiento mínimo (en backends sin carga explícita, aquí se paga la carga);
//! 2. prefill en frío: system + tools del agente con un nonce al inicio (anula la caché), 1 token;
//! 3. mismo prefijo + ~500 tokens nuevos y 128 tokens generados: prefill en caliente (¿reutiliza
//!    la caché KV?) y velocidad de generación.

use super::backend::Backend;
use crate::core::agent_spec::{manager_user_message, AgentSpec};
use crate::core::client::{ChatMessage, ChatRequest, LlamaClient, LlmResponse};
use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Tokens nuevos de un turno típico (resultado de herramienta + instrucción) y tokens generados.
pub const TURN_NEW_TOKENS: f64 = 300.0;
pub const TURN_GEN_TOKENS: f64 = 150.0;
const GEN_TOKENS: usize = 128;
const GOAL: &str = "Revisa el módulo de facturación del proyecto y propón cómo corregir el cálculo de impuestos.";

#[derive(Debug, Clone, Copy)]
pub struct SpeedLimits {
    pub min_tps: f64,
    pub max_turn_secs: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SpeedResult {
    pub model: String,
    pub load_secs: Option<f64>,
    pub first_request_secs: Option<f64>,
    pub n_ctx: Option<usize>,
    pub native_ctx: Option<usize>,
    /// Tokens del prompt del agente (system + tools + mensaje).
    pub prompt_tokens: usize,
    pub cold_prefill_secs: Option<f64>,
    pub cold_prefill_tps: Option<f64>,
    pub warm_new_tokens: Option<usize>,
    pub warm_cached_tokens: Option<usize>,
    pub warm_prefill_secs: Option<f64>,
    /// `Some(true)` = reutilizó la caché KV; `Some(false)` = reprocesó todo; `None` = el backend no lo informa.
    pub cache_reuse: Option<bool>,
    pub gen_tokens: usize,
    pub gen_tps: Option<f64>,
    /// Estimación de un turno típico del agente (prefill en caliente + generación).
    pub turn_secs: Option<f64>,
    /// Arranque en frío: carga + primer prefill completo.
    pub cold_start_secs: Option<f64>,
    pub viable: bool,
    pub reasons: Vec<String>,
    pub error: Option<String>,
}

fn nonce() -> String {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("[oai bench {:x}]\n", ns)
}

/// ~500 tokens de una salida de herramienta verosímil (listado de código).
fn tool_output_filler() -> String {
    let mut s = String::from("Salida de read_file src/billing/rates.rs (líneas 1-15):\n");
    for i in 1..=15 {
        s.push_str(&format!("{i:>3} | pub fn rate_{i}(base: f64) -> f64 {{ base * 1.{i:02} + {i}.0 }}\n"));
    }
    s
}

async fn call(
    client: &LlamaClient,
    spec: &AgentSpec,
    model: &str,
    messages: &[ChatMessage],
    tools: Option<Vec<Value>>,
    max_tokens: usize,
    extra: Value,
) -> Result<LlmResponse> {
    let mut body = spec.extra_body.clone().unwrap_or_else(|| json!({}));
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    client
        .chat(ChatRequest {
            model,
            messages,
            tools,
            temperature: 0.0,
            max_tokens,
            strip_thinking: false,
            extra_body: Some(body),
        })
        .await
}

fn secs(ms: f64) -> f64 {
    ms / 1000.0
}

/// Estima el turno típico y decide si el modelo es viable con los límites dados.
pub fn judge(r: &mut SpeedResult, limits: SpeedLimits, warm_added_tokens: usize) {
    r.reasons.clear();
    if let Some(e) = &r.error {
        r.viable = false;
        r.reasons.push(format!("error: {}", e));
        return;
    }
    let per_new_token = match (r.warm_prefill_secs, warm_added_tokens) {
        (Some(s), n) if n > 0 => Some(s / n as f64),
        _ => r.cold_prefill_tps.filter(|t| *t > 0.0).map(|t| 1.0 / t),
    };
    r.turn_secs = match (per_new_token, r.gen_tps) {
        (Some(p), Some(g)) if g > 0.0 => Some(p * TURN_NEW_TOKENS + TURN_GEN_TOKENS / g),
        _ => None,
    };
    // Router Mode carga explícitamente (`load_secs`); en los demás la carga va en la 1.ª petición.
    let load = r.load_secs.or(r.first_request_secs).unwrap_or(0.0);
    r.cold_start_secs = r.cold_prefill_secs.map(|c| c + load);
    match r.gen_tps {
        Some(g) if g < limits.min_tps => r.reasons.push(format!("genera {:.1} tok/s (< {} mínimo)", g, limits.min_tps)),
        None => r.reasons.push("no se pudo medir la generación".to_string()),
        _ => {}
    }
    if let Some(t) = r.turn_secs {
        if t > limits.max_turn_secs {
            r.reasons.push(format!("un turno típico tarda ~{:.0} s (> {} s)", t, limits.max_turn_secs));
        }
    }
    r.viable = r.reasons.is_empty();
}

/// Contexto común a todas las mediciones de una corrida.
pub struct Probe<'a> {
    pub client: &'a LlamaClient,
    pub backend: &'a Backend,
    pub base_url: &'a str,
    pub spec: &'a AgentSpec,
    pub workspace: &'a Path,
    pub limits: SpeedLimits,
    pub load_timeout: Duration,
}

pub async fn measure(p: &Probe<'_>, model: &str) -> SpeedResult {
    let (client, backend) = (p.client, p.backend);
    let mut r = SpeedResult {
        model: model.to_string(),
        native_ctx: backend.models.iter().find(|m| m.id == model).and_then(|m| m.native_ctx),
        ..Default::default()
    };
    let added = match run(p, model, &mut r).await {
        Ok(added) => added,
        Err(e) => {
            r.error = Some(format!("{:#}", e).chars().take(300).collect());
            0
        }
    };
    backend.unload(client, model).await;
    judge(&mut r, p.limits, added);
    r
}

async fn run(p: &Probe<'_>, model: &str, r: &mut SpeedResult) -> Result<usize> {
    let (client, backend, base_url, spec, workspace, load_timeout) =
        (p.client, p.backend, p.base_url, p.spec, p.workspace, p.load_timeout);
    let llama = backend.kind.is_llama_cpp();
    backend.unload_others(client, base_url, model).await;
    r.load_secs = backend.load(client, base_url, model, load_timeout).await?;

    // 1) Calentamiento (y carga perezosa en backends sin carga explícita)
    let warm_up = [ChatMessage::user("Responde solo: ok")];
    let w = call(client, spec, model, &warm_up, None, 1, json!({})).await?;
    r.first_request_secs = Some(secs(w.elapsed_ms as f64));
    r.n_ctx = backend.loaded_ctx(client, model).await;

    // 2) Prefill en frío con el prompt real del agente
    let mut messages = vec![
        ChatMessage::system(format!("{}{}", nonce(), spec.system_prompt)),
        ChatMessage::user(manager_user_message(workspace, GOAL)),
    ];
    let cold = call(client, spec, model, &messages, Some(spec.tools.clone()), 1, json!({})).await?;
    r.prompt_tokens = cold.prompt_tokens;
    let cold_secs = cold
        .timings
        .prompt_ms
        .map(secs)
        .or(cold.first_token_ms.map(|ms| secs(ms as f64)))
        .unwrap_or(secs(cold.elapsed_ms as f64));
    r.cold_prefill_secs = Some(cold_secs);
    r.cold_prefill_tps = cold
        .timings
        .prompt_per_second()
        .or_else(|| (cold_secs > 0.0).then_some(cold.prompt_tokens as f64 / cold_secs));

    // 3) Mismo prefijo + turno nuevo: prefill en caliente y generación
    messages.push(ChatMessage::assistant("Reviso primero el archivo de tarifas."));
    messages.push(ChatMessage::user(format!(
        "{}\nSin usar herramientas, enumera en palabras los números del uno al cien, uno por línea.",
        tool_output_filler()
    )));
    let mut extra = json!({ "tool_choice": "none" });
    if llama {
        extra["ignore_eos"] = json!(true);
    }
    let warm = call(client, spec, model, &messages, Some(spec.tools.clone()), GEN_TOKENS, extra).await?;
    let added = warm.prompt_tokens.saturating_sub(cold.prompt_tokens);
    r.warm_new_tokens = warm.timings.prompt_n.or(Some(added));
    r.warm_cached_tokens = warm.timings.cache_n;
    r.warm_prefill_secs = warm
        .timings
        .prompt_ms
        .map(secs)
        .or(warm.first_token_ms.map(|ms| secs(ms as f64)));
    r.cache_reuse = match (warm.timings.cache_n, warm.timings.prompt_n) {
        (Some(c), _) if c > 0 => Some(true),
        (Some(0), Some(n)) if n >= warm.prompt_tokens.saturating_sub(8) => Some(false),
        _ => None,
    };
    r.gen_tokens = warm.timings.predicted_n.unwrap_or(warm.completion_tokens);
    r.gen_tps = match (warm.timings.predicted_n, warm.timings.predicted_ms) {
        (Some(n), Some(ms)) if n > 0 && ms > 0.0 => Some(n as f64 * 1000.0 / ms),
        _ => {
            let gen_ms = warm.elapsed_ms.saturating_sub(warm.first_token_ms.unwrap_or(0)) as f64;
            (warm.completion_tokens > 1 && gen_ms > 0.0).then_some(warm.completion_tokens as f64 * 1000.0 / gen_ms)
        }
    };
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> SpeedResult {
        SpeedResult {
            model: "m".into(),
            load_secs: Some(3.0),
            cold_prefill_secs: Some(6.0),
            cold_prefill_tps: Some(160.0),
            warm_prefill_secs: Some(0.55),
            gen_tps: Some(20.0),
            ..Default::default()
        }
    }

    const LIMITS: SpeedLimits = SpeedLimits { min_tps: 3.0, max_turn_secs: 120.0 };

    #[test]
    fn fast_model_with_cache_is_viable() {
        let mut r = base();
        judge(&mut r, LIMITS, 550);
        // 0.55 s / 550 tok * 300 + 150 / 20 = 0.3 + 7.5
        assert!((r.turn_secs.unwrap() - 7.8).abs() < 1e-9);
        assert_eq!(r.cold_start_secs, Some(9.0));
        assert!(r.viable, "{:?}", r.reasons);
    }

    #[test]
    fn slow_generation_or_turns_are_not_viable() {
        let mut slow = base();
        slow.gen_tps = Some(2.0);
        judge(&mut slow, LIMITS, 550);
        assert!(!slow.viable);
        assert!(slow.reasons[0].contains("2.0 tok/s"));

        // Sin reutilizar caché el prefill en caliente cuesta como un prompt entero
        let mut reprocess = base();
        reprocess.warm_prefill_secs = Some(300.0);
        judge(&mut reprocess, LIMITS, 550);
        assert!(!reprocess.viable);
        assert!(reprocess.reasons.iter().any(|m| m.contains("turno típico")));
    }

    #[test]
    fn errors_are_reported_as_not_viable() {
        let mut r = base();
        r.error = Some("el servidor no pudo cargar el modelo".into());
        judge(&mut r, LIMITS, 0);
        assert!(!r.viable);
        assert!(r.reasons[0].starts_with("error:"));
    }

    #[test]
    fn falls_back_to_cold_rate_without_warm_timing() {
        let mut r = base();
        r.warm_prefill_secs = None;
        judge(&mut r, LIMITS, 0);
        // 300 / 160 + 7.5
        assert!((r.turn_secs.unwrap() - (300.0 / 160.0 + 7.5)).abs() < 1e-9);
    }
}
