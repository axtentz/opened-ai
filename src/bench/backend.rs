//! Qué servidor OpenAI-compatible hay detrás de `server.base_url` y qué modelos sirve.
//! El banco no descarga ni lanza modelos: solo usa los que el servidor ya expone.

use crate::core::client::LlamaClient;
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    LlamaServerRouter,
    LlamaServer,
    LlamaSwap,
    Ollama,
    LmStudio,
    Unknown,
}

impl BackendKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::LlamaServerRouter => "llama-server (Router Mode)",
            Self::LlamaServer => "llama-server",
            Self::LlamaSwap => "llama-swap",
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::Unknown => "OpenAI-compatible (desconocido)",
        }
    }

    /// llama.cpp detrás: envía `timings` y acepta `ignore_eos`.
    pub fn is_llama_cpp(&self) -> bool {
        matches!(self, Self::LlamaServerRouter | Self::LlamaServer | Self::LlamaSwap)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ServedModel {
    pub id: String,
    /// Contexto de entrenamiento según el servidor (no el que tiene cargado).
    pub native_ctx: Option<usize>,
    /// Estado en Router Mode / LM Studio (`loaded`, `unloaded`, `loading`…).
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Backend {
    pub kind: BackendKind,
    pub build: Option<String>,
    pub models: Vec<ServedModel>,
}

const PROBE: Duration = Duration::from_secs(5);

fn models_path(client: &LlamaClient, base_url: &str) -> &'static str {
    let root = client.server_root_url();
    if base_url.trim_end_matches('/') != root {
        "/v1/models"
    } else {
        "/models"
    }
}

pub fn parse_models(v: &Value) -> Vec<ServedModel> {
    let as_usize = |x: &Value| x.as_u64().map(|n| n as usize).filter(|n| *n > 0);
    v["data"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m["id"].as_str()?.to_string();
                    let native_ctx = as_usize(&m["context_length"])
                        .or_else(|| as_usize(&m["max_context_length"]))
                        .or_else(|| as_usize(&m["meta"]["n_ctx_train"]));
                    let status = m["status"]["value"]
                        .as_str()
                        .or_else(|| m["state"].as_str())
                        .map(str::to_string);
                    Some(ServedModel { id, native_ctx, status })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub async fn detect(client: &LlamaClient, base_url: &str) -> Result<Backend> {
    let listing = client.get_root_json(models_path(client, base_url), PROBE).await;
    let listing = match listing {
        Ok(v) => v,
        Err(e) => bail!("No se pudo listar modelos en {}: {}", base_url, e),
    };
    let models = parse_models(&listing);
    if models.is_empty() {
        bail!("El servidor en {} no expone ningún modelo en /v1/models", base_url);
    }

    let kind;
    let mut build = None;
    if let Ok(props) = client.get_root_json("/props", PROBE).await {
        if let Some(b) = props["build_info"].as_str() {
            build = Some(b.to_string());
        }
    }
    // Router Mode publica `status: {value, args…}` por modelo (LM Studio usa `state` string).
    let router = listing["data"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|m| m["status"].is_object()));
    if router {
        kind = BackendKind::LlamaServerRouter;
    } else if build.is_some() {
        kind = BackendKind::LlamaServer;
    } else if client.get_root_json("/running", PROBE).await.is_ok() {
        kind = BackendKind::LlamaSwap;
    } else if let Ok(v) = client.get_root_json("/api/version", PROBE).await {
        build = v["version"].as_str().map(|s| format!("ollama {}", s));
        kind = BackendKind::Ollama;
    } else if client.get_root_json("/api/v0/models", PROBE).await.is_ok() {
        kind = BackendKind::LmStudio;
    } else {
        kind = BackendKind::Unknown;
    }
    Ok(Backend { kind, build, models })
}

impl Backend {
    /// Estado actual de un modelo (Router Mode), releyendo `/v1/models`.
    async fn status_of(&self, client: &LlamaClient, base_url: &str, model: &str) -> Option<(String, Value)> {
        let v = client.get_root_json(models_path(client, base_url), PROBE).await.ok()?;
        v["data"].as_array()?.iter().find(|m| m["id"] == model).map(|m| {
            (
                m["status"]["value"].as_str().unwrap_or("").to_string(),
                m["status"].clone(),
            )
        })
    }

    /// Descarga los demás modelos cargados para medir con la RAM libre (solo Router Mode).
    pub async fn unload_others(&self, client: &LlamaClient, base_url: &str, keep: &str) {
        if self.kind != BackendKind::LlamaServerRouter {
            return;
        }
        let Ok(v) = client.get_root_json(models_path(client, base_url), PROBE).await else { return };
        for m in parse_models(&v) {
            let busy = matches!(m.status.as_deref(), Some("loaded") | Some("loading"));
            if busy && m.id != keep {
                self.unload(client, &m.id).await;
            }
        }
    }

    pub async fn unload(&self, client: &LlamaClient, model: &str) {
        if self.kind == BackendKind::LlamaServerRouter {
            let _ = client
                .post_root_json("/models/unload?wait=1", &json!({ "model": model }), Duration::from_secs(120))
                .await;
        }
    }

    /// Carga explícita en Router Mode y devuelve los segundos que tardó. En otros backends la
    /// carga ocurre con la primera petición y se mide ahí (`None`).
    pub async fn load(&self, client: &LlamaClient, base_url: &str, model: &str, timeout: Duration) -> Result<Option<f64>> {
        if self.kind != BackendKind::LlamaServerRouter {
            return Ok(None);
        }
        if let Some((s, _)) = self.status_of(client, base_url, model).await {
            if s == "loaded" {
                return Ok(Some(0.0));
            }
        }
        let t0 = Instant::now();
        client
            .post_root_json("/models/load", &json!({ "model": model }), Duration::from_secs(30))
            .await?;
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let elapsed = t0.elapsed();
            match self.status_of(client, base_url, model).await {
                Some((s, _)) if s == "loaded" => return Ok(Some(elapsed.as_secs_f64())),
                Some((s, status)) if s == "unloaded" && elapsed > Duration::from_secs(2) => {
                    let detail = status.get("exit_code").map(|c| format!(" (exit {})", c)).unwrap_or_default();
                    bail!("el servidor no pudo cargar el modelo{}: ¿RAM insuficiente o GGUF incompatible?", detail);
                }
                _ if elapsed > timeout => bail!("la carga superó {}s", timeout.as_secs()),
                _ => {}
            }
        }
    }

    /// Contexto con el que el servidor tiene cargado el modelo.
    pub async fn loaded_ctx(&self, client: &LlamaClient, model: &str) -> Option<usize> {
        let as_usize = |x: &Value| x.as_u64().map(|n| n as usize).filter(|n| *n > 0);
        match self.kind {
            BackendKind::Ollama => {
                let v = client.get_root_json("/api/ps", PROBE).await.ok()?;
                v["models"].as_array()?.iter().find(|m| m["name"] == model || m["model"] == model).and_then(|m| as_usize(&m["context_length"]))
            }
            BackendKind::LmStudio => {
                let v = client.get_root_json(&format!("/api/v0/models/{}", model), PROBE).await.ok()?;
                as_usize(&v["loaded_context_length"])
            }
            _ => client.model_context_size(model).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_router_lmstudio_and_plain_listings() {
        let router = json!({"data":[{"id":"qwen3.5-2b-q4km","status":{"value":"unloaded"},"context_length":262144}]});
        let m = &parse_models(&router)[0];
        assert_eq!((m.id.as_str(), m.native_ctx, m.status.as_deref()), ("qwen3.5-2b-q4km", Some(262144), Some("unloaded")));

        let lms = json!({"data":[{"id":"granite","state":"not-loaded","max_context_length":131072}]});
        let m = &parse_models(&lms)[0];
        assert_eq!((m.native_ctx, m.status.as_deref()), (Some(131072), Some("not-loaded")));

        let plain = json!({"data":[{"id":"a","meta":{"n_ctx_train":32768}},{"id":"b"},{"object":"sin id"}]});
        let ms = parse_models(&plain);
        assert_eq!(ms.len(), 2);
        assert_eq!(ms[0].native_ctx, Some(32768));
        assert_eq!(ms[1].native_ctx, None);
    }
}
