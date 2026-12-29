//! Cuánta guía recibe cada modelo. Uno de 4-15B necesita encargos pequeños, contexto limpio y frenos;
//! a uno de 20B en adelante esos mismos frenos le hacen perder tiempo, contexto y trabajo.
//!
//! `autonomy: auto` (por defecto) decide por modelo y por contexto disponible; `direct` y `guided` lo fijan.

use crate::config::HarnessConfig;
use crate::core::client::LlamaClient;
use regex::Regex;
use std::sync::OnceLock;
use std::time::Duration;

/// Hasta aquí (miles de millones de parámetros) un modelo se considera pequeño.
const SMALL_MAX_B: f64 = 16.0;
/// Con menos contexto que esto no cabe leer, pensar y escribir en una sola conversación.
const MIN_DIRECT_CONTEXT: usize = 24_000;
const MAX_ANSWER: usize = 24_576;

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

/// `true` = el modelo trabaja por su cuenta; `false` = encargos guiados. Si no se sabe el tamaño, guiado.
pub async fn is_direct(client: &LlamaClient, config: &HarnessConfig, model: &str, context: usize) -> bool {
    match config.autonomy.as_str() {
        "direct" => true,
        "guided" => false,
        _ if context < MIN_DIRECT_CONTEXT => false,
        _ => {
            let size = match size_from_name(model) {
                Some(s) => Some(s),
                None => size_from_server(client, model).await,
            };
            size.is_some_and(|s| s > SMALL_MAX_B)
        }
    }
}

/// Tokens por respuesta: razonar y escribir un archivo comparten este límite, y si no caben se
/// pierde todo el turno. Nunca baja lo configurado.
pub fn answer_budget(configured: usize, context: usize) -> usize {
    configured.max((context * 3 / 8).min(MAX_ANSWER))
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
        assert_eq!(answer_budget(12288, 65536), 24576);
        assert_eq!(answer_budget(2048, 32768), 12288);
        assert_eq!(answer_budget(30000, 65536), 30000);
    }
}
