//! Quién hace el trabajo y con cuánto margen. Son dos decisiones distintas:
//! - **Manos a la obra** (`hands_on`): el agente principal lee, escribe y prueba lo corto él mismo. Lo
//!   largo se encarga siempre, sea cual sea el modelo: lo decide el tamaño de la tarea, no la ventana.
//! - **Confianza** (`trusted`): un modelo de más de 16B no necesita los controles contra invenciones que
//!   sí ayudan a uno de 4-15B.
//!
//! `autonomy: auto` (por defecto) decide por modelo y contexto; `direct` y `guided` lo fijan.

use crate::config::HarnessConfig;
use crate::core::client::LlamaClient;
use regex::Regex;
use std::sync::OnceLock;
use std::time::Duration;

/// Hasta aquí (miles de millones de parámetros) un modelo se considera pequeño.
const SMALL_MAX_B: f64 = 16.0;
/// Con menos contexto que esto no cabe leer, pensar y escribir en una sola conversación.
const MIN_TRUSTED_CONTEXT: usize = 24_000;
/// Por debajo, las instrucciones y herramientas de los dos papeles no dejan sitio para trabajar.
const MIN_HANDS_ON_CONTEXT: usize = 12_000;
/// Un modelo más pequeño que esto se pierde con tantas herramientas a la vez.
const MIN_HANDS_ON_B: f64 = 3.0;
const MAX_ANSWER: usize = 24_576;
/// En CPU, un modelo pequeño que se pone a divagar tarda minutos en llegar al límite.
const MAX_SMALL_ANSWER: usize = 8_192;
/// A partir de aquí una tarea es larga aunque sobre contexto.
const MAX_OWN_WORK: usize = 8_000;

pub const MODES: &[&str] = &["auto", "direct", "guided"];

/// Tamaño según el nombre: `qwen4-35b` → 35, `Qwen3.5-4B-Q4_K_M` → 4, `mixtral-8x7b` → 56.
/// En `35B-A3B` cuenta el total, no los parámetros activos.
fn size_from_name(model: &str) -> Option<f64> {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"(?i)(?:^|[^a-z0-9.])(?:(\d+)x)?(\d+(?:\.\d+)?)b(?:[^a-z0-9]|$)").unwrap());
    let c = re.captures(model)?;
    let experts = c.get(1).and_then(|m| m.as_str().parse::<f64>().ok()).unwrap_or(1.0);
    Some(experts * c[2].parse::<f64>().ok()?)
}

/// Lo que declara el servidor (`meta.n_params` de llama-server) cuando el nombre no lo dice.
async fn size_from_server(client: &LlamaClient, model: &str) -> Option<f64> {
    let v = client.get_root_json("/v1/models", Duration::from_secs(3)).await.ok()?;
    let entry = v["data"].as_array()?.iter().find(|m| m["id"] == model)?;
    entry["meta"]["n_params"].as_f64().map(|n| n / 1e9)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Autonomy {
    pub hands_on: bool,
    pub trusted: bool,
}

fn decide_auto(size: Option<f64>, context: usize) -> Autonomy {
    Autonomy {
        hands_on: context >= MIN_HANDS_ON_CONTEXT && size.is_none_or(|s| s >= MIN_HANDS_ON_B),
        trusted: context >= MIN_TRUSTED_CONTEXT && size.is_some_and(|s| s > SMALL_MAX_B),
    }
}

pub async fn decide(client: &LlamaClient, config: &HarnessConfig, model: &str, context: usize) -> Autonomy {
    match config.autonomy.as_str() {
        "direct" => Autonomy { hands_on: true, trusted: true },
        "guided" => Autonomy { hands_on: false, trusted: false },
        _ => {
            let size = match size_from_name(model) {
                Some(s) => Some(s),
                None => size_from_server(client, model).await,
            };
            decide_auto(size, context)
        }
    }
}

/// Tokens por respuesta: razonar y escribir un archivo comparten este límite, y si no caben se
/// pierde todo el turno. Nunca baja lo configurado, que es lo único que se reserva.
pub fn answer_budget(configured: usize, context: usize, trusted: bool) -> usize {
    configured.max((context * 3 / 8).min(if trusted { MAX_ANSWER } else { MAX_SMALL_ANSWER }))
}

/// Tokens que el agente principal lee y escribe por su cuenta antes de tener que encargar el resto.
pub fn own_work_limit(config: &HarnessConfig, context: usize) -> usize {
    match config.context_budget.delegate_above_tokens {
        Some(0) => usize::MAX,
        Some(n) => n,
        None => (context / 4).min(MAX_OWN_WORK),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_comes_from_the_total_in_the_name() {
        for (name, want) in [
            ("qwen4-35b", Some(35.0)),
            ("Qwen4-35B-A3B-UD-IQ2_XXS", Some(35.0)),
            ("qwen35-4b", Some(4.0)),
            ("unsloth/Qwen3.5-4B-GGUF", Some(4.0)),
            ("lfm-1.2b", Some(1.2)),
            ("mixtral-8x7b-instruct", Some(56.0)),
            ("qwen38-distill", None),
            ("web4bots", None),
        ] {
            assert_eq!(size_from_name(name), want, "{}", name);
        }
    }

    #[test]
    fn answer_budget_grows_with_the_context_but_never_shrinks() {
        assert_eq!(answer_budget(12288, 65536, true), 24576);
        assert_eq!(answer_budget(2048, 32768, true), 12288);
        assert_eq!(answer_budget(30000, 65536, true), 30000);
        assert_eq!(answer_budget(4096, 65536, false), 8192);
        assert_eq!(answer_budget(1536, 16384, false), 6144);
    }

    #[test]
    fn small_models_do_short_work_themselves_but_keep_their_controls() {
        let a = |s, c| decide_auto(s, c);
        assert_eq!(a(Some(35.0), 65536), Autonomy { hands_on: true, trusted: true });
        assert_eq!(a(Some(4.0), 16384), Autonomy { hands_on: true, trusted: false });
        assert_eq!(a(None, 65536), Autonomy { hands_on: true, trusted: false });
        assert_eq!(a(Some(2.0), 65536), Autonomy { hands_on: false, trusted: false });
        assert_eq!(a(Some(35.0), 8192), Autonomy { hands_on: false, trusted: false });
    }
}
