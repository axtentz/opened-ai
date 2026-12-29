//! `summary.md` y tabla de consola de una corrida del banco.

use super::assign::{Assignment, RoleScore};
use super::backend::{Backend, BackendKind};
use super::hw::Hardware;
use super::quality::CaseResult;
use super::speed::{SpeedLimits, SpeedResult, TURN_GEN_TOKENS, TURN_NEW_TOKENS};
use serde::Serialize;
use std::path::PathBuf;

pub struct ProfileOut {
    pub name: String,
    pub path: PathBuf,
    pub notes: Vec<String>,
    pub error: Option<String>,
}

pub struct QualityReport {
    pub roles: Vec<String>,
    pub scores: Vec<RoleScore>,
    pub assignments: Vec<Assignment>,
    pub cases: Vec<CaseResult>,
    pub min_score: f64,
    /// Modelos cuya criba se cortó por presupuesto.
    pub cut_short: Vec<String>,
    pub profile: Option<ProfileOut>,
}

fn pct(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

fn render_assignment(s: &mut String, q: &QualityReport) {
    s.push_str("## Asignación recomendada\n\n");
    if q.assignments.is_empty() {
        s.push_str("Ningún modelo completó la criba.\n\n");
        return;
    }
    s.push_str("| Rol | Modelo | Casos aprobados | Éxitos/min | Motivo |\n|---|---|---|---|---|\n");
    for a in &q.assignments {
        s.push_str(&format!(
            "| `{}` | `{}` | {}/{} ({}){} | {:.1} | {} |\n",
            a.role,
            a.model,
            a.passed,
            a.run,
            pct(a.score),
            if a.below_min { format!(" ⚠ bajo el mínimo ({})", pct(q.min_score)) } else { String::new() },
            a.per_min,
            a.reason
        ));
    }
    match &q.profile {
        Some(p) if p.error.is_none() => {
            s.push_str(&format!("\nPerfil guardado en `{}`. Úsalo con `oai --profile {} chat`.\n", p.path.display(), p.name));
            for n in &p.notes {
                s.push_str(&format!("- {}\n", n));
            }
        }
        Some(p) => s.push_str(&format!("\nNo se guardó el perfil `{}`: {}\n", p.name, p.error.as_deref().unwrap_or(""))),
        None => s.push_str("\nPara guardar esta asignación como perfil, repite con `--save-profile <nombre>`.\n"),
    }
    if q.assignments.iter().any(|a| a.below_min) {
        s.push_str("\n> Algún rol quedó bajo el mínimo: ningún modelo servido lo cumple con fiabilidad. Prueba un modelo mayor o revisa los fallos más abajo.\n");
    }
    s.push('\n');
}

fn render_quality(s: &mut String, q: &QualityReport) {
    s.push_str("\n## Calidad por rol (criba de tool calls)\n\n");
    let mut models: Vec<&str> = Vec::new();
    for sc in &q.scores {
        if !models.contains(&sc.model.as_str()) {
            models.push(&sc.model);
        }
    }
    s.push_str("| Modelo |");
    for r in &q.roles {
        s.push_str(&format!(" `{}` |", r));
    }
    s.push_str("\n|---|");
    s.push_str(&"---|".repeat(q.roles.len()));
    s.push('\n');
    for m in &models {
        s.push_str(&format!("| `{}` |", m));
        for r in &q.roles {
            match q.scores.iter().find(|sc| &sc.model == m && &sc.role == r) {
                Some(sc) => s.push_str(&format!(
                    " {}/{} ({}) · {:.1} s{} |",
                    sc.passed,
                    sc.run,
                    pct(sc.score()),
                    sc.secs_per_case(),
                    if sc.complete() { "" } else { " ⌛" }
                )),
                None => s.push_str(" — |"),
            }
        }
        s.push('\n');
    }
    s.push_str("\nCelda: casos aprobados · segundos por caso. ⌛ = criba incompleta por presupuesto.\n");
    if !q.cut_short.is_empty() {
        s.push_str(&format!(
            "\nEl presupuesto cortó la criba de: {}. Sus porcentajes salen de menos casos y son menos fiables.\n",
            q.cut_short.iter().map(|m| format!("`{}`", m)).collect::<Vec<_>>().join(", ")
        ));
    }
    let recovered = q.cases.iter().filter(|c| c.native == Some(false)).count();
    if recovered > 0 {
        s.push_str(&format!(
            "\n{} llamadas llegaron como texto y las recuperó el parser del harness (no eran `tool_calls` nativos).\n",
            recovered
        ));
    }

    s.push_str("\n## Fallos por modelo\n\n");
    for m in &models {
        let fails: Vec<&CaseResult> = q.cases.iter().filter(|c| &c.model == m && !c.pass).collect();
        if fails.is_empty() {
            continue;
        }
        s.push_str(&format!("<details><summary><code>{}</code>: {} fallos</summary>\n\n", m, fails.len()));
        for c in fails {
            let detail = match (&c.call_args, c.answer.trim()) {
                (Some(a), _) => format!(" — args: `{}`", short_json(a)),
                (None, t) if !t.is_empty() => format!(" — respuesta: \"{}\"", t.chars().take(120).collect::<String>().replace('\n', " ")),
                _ => String::new(),
            };
            s.push_str(&format!("- `{}` / `{}`: {}{}\n", c.role, c.id, c.reason, detail));
        }
        s.push_str("\n</details>\n\n");
    }
}

/// Líneas de consola con la asignación final.
pub fn assignment_lines(q: &QualityReport) -> Vec<String> {
    let mut v = vec!["Asignación recomendada:".to_string()];
    for a in &q.assignments {
        v.push(format!(
            "  {:<12} → {:<24} {}/{} ({}){}",
            a.role,
            a.model,
            a.passed,
            a.run,
            pct(a.score),
            if a.below_min { "  ⚠ bajo el mínimo" } else { "" }
        ));
    }
    match &q.profile {
        Some(p) if p.error.is_none() => v.push(format!("✅ Perfil: {}  →  oai --profile {} chat", p.path.display(), p.name)),
        Some(p) => v.push(format!("✗ Perfil no guardado: {}", p.error.as_deref().unwrap_or(""))),
        None => {}
    }
    v
}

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

pub fn render_summary(
    meta: &RunMeta,
    hw: &Hardware,
    backend: &Backend,
    limits: SpeedLimits,
    results: &[SpeedResult],
    quality: Option<&QualityReport>,
) -> String {
    let mut s = String::new();
    s.push_str("# oai bench\n\n");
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

    if let Some(q) = quality {
        render_assignment(&mut s, q);
    }
    s.push_str("## Velocidad\n\n");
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
    if let Some(q) = quality {
        render_quality(&mut s, q);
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
         - **Criba de tool calls**: cada rol responde a su suite de casos con su system prompt, tools y primer mensaje reales. Un caso se aprueba si la llamada se puede leer, cumple el esquema, usa la herramienta correcta con los argumentos correctos o, en los casos de abstención, responde sin herramientas.\n\
         - **Asignación**: por rol, entre los modelos a un caso o menos del mejor (y sobre el mínimo, si alguno lo alcanza), gana el de más éxitos por minuto. Si el modelo del TI Manager está en ese grupo se prefiere, para no cambiar de modelo en cada delegación.\n",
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
        let md = render_summary(&meta, &hw, &backend, SpeedLimits { min_tps: 3.0, max_turn_secs: 120.0 }, &[slow, fast], None);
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

fn short_json(v: &serde_json::Value) -> String {
    let s = v.to_string().replace('`', "'");
    if s.chars().count() > 160 {
        format!("{}…", s.chars().take(160).collect::<String>())
    } else {
        s
    }
}
