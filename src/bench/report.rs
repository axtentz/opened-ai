//! `summary.md` y tabla de consola de una corrida del banco.

use super::backend::{Backend, BackendKind};
use super::hw::Hardware;
use super::speed::{SpeedLimits, SpeedResult, TURN_GEN_TOKENS, TURN_NEW_TOKENS};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct RunMeta {
    pub started_utc: String,
    pub oai_version: String,
    pub server: String,
    pub agent: String,
    pub context_budget: usize,
}

fn f1(v: Option<f64>) -> String {
    v.map(|x| format!("{:.1}", x)).unwrap_or_else(|| "—".into())
}
fn f0(v: Option<f64>) -> String {
    v.map(|x| format!("{:.0}", x)).unwrap_or_else(|| "—".into())
}
fn n(v: Option<usize>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "—".into())
}
fn cache(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "sí",
        Some(false) => "**no**",
        None => "?",
    }
}

/// Viables primero, y dentro de cada grupo el turno típico más corto.
pub fn sorted(results: &[SpeedResult]) -> Vec<&SpeedResult> {
    let mut v: Vec<&SpeedResult> = results.iter().collect();
    v.sort_by(|a, b| {
        b.viable
            .cmp(&a.viable)
            .then(a.turn_secs.unwrap_or(f64::MAX).total_cmp(&b.turn_secs.unwrap_or(f64::MAX)))
    });
    v
}

pub fn warnings(meta: &RunMeta, backend: &Backend, results: &[SpeedResult]) -> Vec<String> {
    let mut w = Vec::new();
    // Contexto insuficiente, agrupado por tamaño: con Router Mode todos suelen compartir `-c`.
    let mut short: std::collections::BTreeMap<usize, Vec<&str>> = std::collections::BTreeMap::new();
    for r in results {
        if let Some(ctx) = r.n_ctx.filter(|c| *c < meta.context_budget) {
            short.entry(ctx).or_default().push(&r.model);
        }
    }
    for (ctx, models) in short {
        let who = if models.len() == results.len() && results.len() > 1 {
            "Todos los modelos están cargados".to_string()
        } else {
            format!("{} está cargado", models.iter().map(|m| format!("`{}`", m)).collect::<Vec<_>>().join(", "))
        };
        w.push(format!(
            "{} con {} tokens de contexto, pero tu config presupone {} (`context_budget.max_context_tokens`). Sube el contexto en el servidor (`-c`) o baja el presupuesto.",
            who, ctx, meta.context_budget
        ));
    }
    for r in results {
        if r.cache_reuse == Some(false) {
            w.push(format!(
                "`{}` reprocesa el prompt completo en cada turno (no reutiliza la caché KV): cada turno paga el prefill entero.",
                r.model
            ));
        }
    }
    if backend.kind == BackendKind::Ollama {
        w.push("Ollama carga los modelos con un `num_ctx` pequeño por defecto y recorta el prompt sin avisar: revisa la columna n_ctx.".into());
    }
    w
}

pub fn render_summary(meta: &RunMeta, hw: &Hardware, backend: &Backend, limits: SpeedLimits, results: &[SpeedResult]) -> String {
    let mut s = String::new();
    s.push_str("# oai bench: velocidad por modelo\n\n");
    s.push_str(&format!("- Fecha (UTC): {}\n", meta.started_utc));
    s.push_str(&format!("- oai {} · agente de referencia: `{}`\n", meta.oai_version, meta.agent));
    s.push_str(&format!(
        "- Servidor: {} · {}{}\n",
        meta.server,
        backend.kind.label(),
        backend.build.as_ref().map(|b| format!(" ({})", b)).unwrap_or_default()
    ));
    s.push_str(&format!("- Hardware: {}\n", hw.one_line()));
    s.push_str(&format!(
        "- Límites: generación ≥ {} tok/s y turno típico ≤ {} s\n\n",
        limits.min_tps, limits.max_turn_secs
    ));

    let viable = results.iter().filter(|r| r.viable).count();
    s.push_str(&format!("**{} de {} modelos son viables en esta máquina.**\n\n", viable, results.len()));

    s.push_str("| Modelo | Viable | Turno típico (s) | Generación (tok/s) | Prefill frío (tok/s) | Reutiliza caché | Arranque en frío (s) | Carga (s) | n_ctx | Prompt del agente (tok) |\n");
    s.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for r in sorted(results) {
        s.push_str(&format!(
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r.model,
            if r.viable { "sí" } else { "**no**" },
            f1(r.turn_secs),
            f1(r.gen_tps),
            f0(r.cold_prefill_tps),
            cache(r.cache_reuse),
            f1(r.cold_start_secs),
            f1(r.load_secs),
            n(r.n_ctx),
            r.prompt_tokens
        ));
    }

    let rejected: Vec<&SpeedResult> = results.iter().filter(|r| !r.viable).collect();
    if !rejected.is_empty() {
        s.push_str("\n## Por qué no son viables\n\n");
        for r in rejected {
            s.push_str(&format!("- `{}`: {}\n", r.model, r.reasons.join("; ")));
        }
    }
    let w = warnings(meta, backend, results);
    if !w.is_empty() {
        s.push_str("\n## Avisos\n\n");
        for line in w {
            s.push_str(&format!("- {}\n", line));
        }
    }
    s.push_str(&format!(
        "\n## Cómo se mide\n\n\
         - **Prefill frío**: system prompt y tools reales de `{agent}` con un nonce al inicio, para que no haya caché.\n\
         - **Prefill en caliente**: el mismo prefijo más una salida de herramienta de ~500 tokens. Si el servidor informa `cache_n`, se sabe si reutilizó la caché KV.\n\
         - **Generación**: 128 tokens forzados (`ignore_eos` en llama.cpp).\n\
         - **Turno típico** = {new} tokens nuevos al ritmo del prefill en caliente + {gen} tokens generados. Es una estimación para comparar modelos, no un tiempo garantizado.\n\
         - **Arranque en frío** = carga + primer prefill completo: lo que espera el primer mensaje de una sesión.\n\
         - Esta etapa solo mide velocidad. La calidad de las tool calls por rol es la etapa siguiente.\n",
        agent = meta.agent,
        new = TURN_NEW_TOKENS,
        gen = TURN_GEN_TOKENS
    ));
    s
}

pub fn console_line(r: &SpeedResult) -> String {
    if let Some(e) = &r.error {
        return format!("  ✗ {:<24} {}", r.model, e);
    }
    format!(
        "  {} {:<24} gen {:>5} tok/s · prefill {:>5} tok/s · caché {:<6} · turno ~{:>5} s · carga {:>4} s",
        if r.viable { "✓" } else { "✗" },
        r.model,
        f1(r.gen_tps),
        f0(r.cold_prefill_tps),
        cache(r.cache_reuse).trim_matches('*'),
        f1(r.turn_secs),
        f1(r.load_secs)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_orders_viable_first_and_explains_rejections() {
        let meta = RunMeta {
            started_utc: "2026-12-16 15:00".into(),
            oai_version: "0.2.0".into(),
            server: "http://127.0.0.1:8080/v1".into(),
            agent: "ti_manager".into(),
            context_budget: 16384,
        };
        let backend = Backend { kind: BackendKind::LlamaServerRouter, build: Some("b13373".into()), models: vec![] };
        let hw = Hardware {
            os: "Windows 11".into(),
            arch: "x86_64".into(),
            cpu: "CPU".into(),
            physical_cores: Some(4),
            logical_cores: 8,
            ram_total_gb: 16.0,
            ram_available_gb: 8.0,
            gpus: vec![],
        };
        let slow = SpeedResult { model: "lento".into(), viable: false, reasons: vec!["genera 2.0 tok/s".into()], n_ctx: Some(8192), ..Default::default() };
        let fast = SpeedResult { model: "rapido".into(), viable: true, turn_secs: Some(8.0), cache_reuse: Some(false), ..Default::default() };
        let md = render_summary(&meta, &hw, &backend, SpeedLimits { min_tps: 3.0, max_turn_secs: 120.0 }, &[slow, fast]);
        assert!(md.find("`rapido`").unwrap() < md.find("`lento`").unwrap());
        assert!(md.contains("**1 de 2 modelos son viables"));
        assert!(md.contains("- `lento`: genera 2.0 tok/s"));
        assert!(md.contains("`lento` está cargado con 8192 tokens de contexto, pero tu config presupone 16384"));
        assert!(md.contains("`rapido` reprocesa el prompt completo"));
    }
}

#[cfg(test)]
mod warning_tests {
    use super::*;

    #[test]
    fn same_short_context_on_every_model_is_one_warning() {
        let meta = RunMeta {
            started_utc: String::new(),
            oai_version: String::new(),
            server: String::new(),
            agent: "ti_manager".into(),
            context_budget: 16384,
        };
        let backend = Backend { kind: BackendKind::LlamaServerRouter, build: None, models: vec![] };
        let rs: Vec<SpeedResult> = ["a", "b", "c"]
            .iter()
            .map(|m| SpeedResult { model: m.to_string(), n_ctx: Some(8192), ..Default::default() })
            .collect();
        let w = warnings(&meta, &backend, &rs);
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("Todos los modelos están cargados con 8192"));
    }
}
