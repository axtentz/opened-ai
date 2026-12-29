//! `oai bench`: elige el mejor modelo para cada agente de `oai chat` con los modelos que el
//! servidor del usuario ya sirve, midiendo en su propia máquina. Diseño: docs/oai-bench-design.md.
//!
//! 1. Descubrimiento: backend, hardware y contexto real de cada modelo.
//! 2. Velocidad: carga, prefill frío y en caliente, generación → qué modelos son viables.
//! 3. Criba de tool calls por rol (solo modelos viables), dentro del presupuesto de tiempo.
//! 4. Asignación de un modelo por rol y, si se pide, perfil para `oai --profile <nombre>`.

mod assign;
mod backend;
mod hw;
mod quality;
mod report;
mod speed;

use crate::config::HarnessConfig;
use crate::core::agent_spec::{agent_spec, AgentSpec};
use crate::core::client::LlamaClient;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(clap::Args, Debug, Clone)]
pub struct BenchArgs {
    /// Modelos a evaluar, separados por comas (por defecto: todos los que lista el servidor)
    #[arg(long, value_delimiter = ',')]
    pub models: Vec<String>,
    /// Roles a evaluar, separados por comas (por defecto: todos los que tienen suite)
    #[arg(long, value_delimiter = ',')]
    pub roles: Vec<String>,
    /// Velocidad de generación mínima para considerar un modelo usable (tok/s)
    #[arg(long, default_value_t = 3.0)]
    pub min_tps: f64,
    /// Duración máxima aceptable de un turno típico del agente (segundos)
    #[arg(long, default_value_t = 120.0)]
    pub max_turn_secs: f64,
    /// Proporción mínima de casos aprobados para dar un rol por bueno (0-1)
    #[arg(long, default_value_t = 0.8)]
    pub min_score: f64,
    /// Repeticiones de cada caso de la criba
    #[arg(long, default_value_t = 1)]
    pub reps: u32,
    /// Tiempo total para la criba, repartido entre los modelos viables (ej. 30m, 2h, 45)
    #[arg(long)]
    pub budget: Option<String>,
    /// Guarda el resultado como perfil: `oai --profile <NOMBRE> chat`
    #[arg(long, value_name = "NOMBRE")]
    pub save_profile: Option<String>,
    /// Reemplaza el perfil si ya existe
    #[arg(long)]
    pub force: bool,
    /// Solo la etapa de velocidad (sin criba de tool calls)
    #[arg(long)]
    pub speed_only: bool,
    /// Agente cuyo system prompt y tools se usan para medir la velocidad
    #[arg(long, default_value = "ti_manager")]
    pub agent: String,
    /// Carpeta de resultados (por defecto `<workspace>/.harness/bench/<fecha>`)
    #[arg(long)]
    pub out: Option<PathBuf>,
}

/// `AAAAMMDD-HHMMSS` y `AAAA-MM-DD HH:MM` en UTC, sin dependencias de fechas.
fn utc_stamps(epoch_secs: u64) -> (String, String) {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant, civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, h, mi, s),
        format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, h, mi),
    )
}

/// `30m`, `2h`, `90s` o minutos sin unidad.
fn parse_budget(s: &str) -> Result<Duration> {
    let s = s.trim().to_lowercase();
    let (num, mult) = match s.chars().last() {
        Some('h') => (&s[..s.len() - 1], 3600.0),
        Some('m') => (&s[..s.len() - 1], 60.0),
        Some('s') => (&s[..s.len() - 1], 1.0),
        _ => (s.as_str(), 60.0),
    };
    let v: f64 = num.trim().parse().with_context(|| format!("Presupuesto inválido `{}` (usa 30m, 2h, 90s)", s))?;
    if v <= 0.0 {
        bail!("El presupuesto debe ser positivo");
    }
    Ok(Duration::from_secs_f64(v * mult))
}

pub async fn run_bench(config: &HarnessConfig, workspace: &Path, args: &BenchArgs) -> Result<()> {
    let epoch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (dir_stamp, human_stamp) = utc_stamps(epoch);
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| workspace.join(".harness").join("bench").join(&dir_stamp));
    // Workspace neutro: los prompts no dependen del proyecto donde se corre el banco
    let bench_ws = out_dir.join("ws");
    fs::create_dir_all(&bench_ws).with_context(|| format!("No se pudo crear {}", bench_ws.display()))?;
    let budget = args.budget.as_deref().map(parse_budget).transpose()?;

    let speed_spec = agent_spec(config, &bench_ws, &args.agent)?;
    let client = LlamaClient::new(config.server.clone())?;
    let base_url = config.server.base_url.clone();
    let limits = speed::SpeedLimits { min_tps: args.min_tps, max_turn_secs: args.max_turn_secs };

    let hw = hw::detect();
    println!("🖥  {}", hw.one_line());
    let backend = backend::detect(&client, &base_url).await?;
    println!(
        "🔌 {} en {}{} · {} modelos",
        backend.kind.label(),
        base_url,
        backend.build.as_ref().map(|b| format!(" ({})", b)).unwrap_or_default(),
        backend.models.len()
    );

    let models: Vec<String> = if args.models.is_empty() {
        backend.models.iter().map(|m| m.id.clone()).collect()
    } else {
        let missing: Vec<&String> = args.models.iter().filter(|m| !backend.models.iter().any(|s| &s.id == *m)).collect();
        if !missing.is_empty() {
            let served: Vec<&str> = backend.models.iter().map(|m| m.id.as_str()).collect();
            bail!("El servidor no sirve {:?}. Disponibles: {}", missing, served.join(", "));
        }
        args.models.clone()
    };

    // Roles con suite que existen en la config, en orden de prioridad
    let suites: BTreeMap<String, quality::Suite> = quality::suites().into_iter().map(|s| (s.role.clone(), s)).collect();
    let roles: Vec<String> = quality::ROLE_PRIORITY
        .iter()
        .map(|r| r.to_string())
        .filter(|r| config.agents.contains_key(r) && suites.contains_key(r))
        .filter(|r| args.roles.is_empty() || args.roles.contains(r))
        .collect();
    if !args.speed_only && roles.is_empty() {
        bail!("Ningún rol para evaluar: los roles con suite son {:?}", quality::ROLE_PRIORITY);
    }

    let meta = report::RunMeta {
        started_utc: human_stamp.clone(),
        oai_version: env!("CARGO_PKG_VERSION").to_string(),
        server: base_url.clone(),
        agent: args.agent.clone(),
        context_budget: config.context_budget.max_context_tokens,
    };
    fs::write(
        out_dir.join("run.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "meta": meta, "hardware": hw, "backend": backend, "roles": roles,
            "limits": { "min_tps": args.min_tps, "max_turn_secs": args.max_turn_secs, "min_score": args.min_score },
            "reps": args.reps, "budget_secs": budget.map(|b| b.as_secs()),
        }))?,
    )?;

    // ── Velocidad ──────────────────────────────────────────────────────────────
    println!("⏱  Velocidad con el prompt real de `{}` ({} modelos)…", args.agent, models.len());
    let load_timeout = Duration::from_secs(config.server.timeout_seconds.clamp(60, 1800));
    let probe = speed::Probe {
        client: &client,
        backend: &backend,
        base_url: &base_url,
        spec: &speed_spec,
        workspace: &bench_ws,
        limits,
        load_timeout,
    };
    let mut speed_jsonl = OpenOptions::new().create(true).append(true).open(out_dir.join("speed.jsonl"))?;
    let mut speed_results = Vec::new();
    for model in &models {
        let r = speed::measure(&probe, model).await;
        println!("{}", report::console_line(&r));
        writeln!(speed_jsonl, "{}", serde_json::to_string(&r)?)?;
        speed_results.push(r);
    }
    let viable: Vec<&speed::SpeedResult> = speed_results.iter().filter(|r| r.viable).collect();
    println!("{} de {} modelos son viables en esta máquina.", viable.len(), speed_results.len());

    // ── Criba de tool calls ────────────────────────────────────────────────────
    let mut quality_report: Option<report::QualityReport> = None;
    if !args.speed_only && !viable.is_empty() {
        let specs: Vec<AgentSpec> = roles.iter().map(|r| agent_spec(config, &bench_ws, r)).collect::<Result<_>>()?;
        let agents: Vec<String> = config.agents.keys().cloned().collect();
        let totals: BTreeMap<String, usize> = roles.iter().map(|r| (r.clone(), suites[r].cases.len())).collect();
        let cases_per_model: usize = totals.values().sum::<usize>() * args.reps as usize;
        let estimate: f64 = viable.iter().map(|r| r.turn_secs.unwrap_or(30.0) * cases_per_model as f64).sum();
        println!(
            "🧪 Criba de tool calls: {} roles · {} casos por modelo · estimado ~{:.0} min{}",
            roles.len(),
            cases_per_model,
            estimate / 60.0,
            budget.map(|b| format!(" (presupuesto {:.0} min)", b.as_secs_f64() / 60.0)).unwrap_or_default()
        );
        let per_model_budget = budget.map(|b| b / viable.len() as u32);
        let mut roles_jsonl = OpenOptions::new().create(true).append(true).open(out_dir.join("roles.jsonl"))?;
        let mut case_results: Vec<quality::CaseResult> = Vec::new();
        let mut cut_short: Vec<String> = Vec::new();

        for sr in &viable {
            let model = sr.model.as_str();
            println!("  ▸ {}", model);
            backend.unload_others(&client, &base_url, model).await;
            if let Err(e) = backend.load(&client, &base_url, model, load_timeout).await {
                println!("    ✗ no se pudo cargar: {:#}", e);
                continue;
            }
            let deadline = per_model_budget.map(|b| Instant::now() + b);
            'roles: for spec in &specs {
                let suite = &suites[&spec.agent];
                let (mut passed, mut run, mut secs) = (0usize, 0usize, 0.0f64);
                print!("    {:<12} ", spec.agent);
                let _ = std::io::stdout().flush();
                for rep in 0..args.reps {
                    for case in &suite.cases {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            println!(" ⌛ presupuesto agotado");
                            cut_short.push(model.to_string());
                            break 'roles;
                        }
                        let r = match quality::run_case(&probe, spec, model, case, &agents).await {
                            Ok(mut r) => {
                                r.rep = rep;
                                r
                            }
                            Err(e) => quality::CaseResult {
                                model: model.to_string(),
                                role: spec.agent.clone(),
                                id: case.id.clone(),
                                rep,
                                reason: format!("error: {:#}", e).chars().take(200).collect(),
                                ..Default::default()
                            },
                        };
                        print!("{}", if r.pass { "✓" } else { "·" });
                        let _ = std::io::stdout().flush();
                        passed += usize::from(r.pass);
                        run += 1;
                        secs += r.secs;
                        writeln!(roles_jsonl, "{}", serde_json::to_string(&r)?)?;
                        case_results.push(r);
                    }
                }
                println!("  {}/{} · {:.1} s/caso", passed, run, if run > 0 { secs / run as f64 } else { 0.0 });
            }
            backend.unload(&client, model).await;
        }

        let scores = assign::aggregate(&case_results, &totals, args.reps);
        let assignments = assign::assign(&roles, &scores, args.min_score);
        let mut profile = None;
        if let Some(name) = &args.save_profile {
            let served: Vec<String> = backend.models.iter().map(|m| m.id.clone()).collect();
            let header = format!(
                "# Perfil generado por `oai bench` ({} UTC) en: {}\n# Servidor: {} · resultados en {}",
                human_stamp,
                hw.one_line(),
                base_url,
                out_dir.display()
            );
            match assign::write_profile(config, &assignments, &served, name, args.force, &header) {
                Ok((path, notes)) => profile = Some(report::ProfileOut { name: name.clone(), path, notes, error: None }),
                Err(e) => {
                    profile = Some(report::ProfileOut { name: name.clone(), path: PathBuf::new(), notes: vec![], error: Some(format!("{:#}", e)) })
                }
            }
        }
        quality_report = Some(report::QualityReport {
            roles: roles.clone(),
            scores,
            assignments,
            cases: case_results,
            min_score: args.min_score,
            cut_short,
            profile,
        });
    }

    let summary = report::render_summary(&meta, &hw, &backend, limits, &speed_results, quality_report.as_ref());
    fs::write(out_dir.join("summary.md"), &summary)?;
    println!();
    if let Some(q) = &quality_report {
        for line in report::assignment_lines(q) {
            println!("{}", line);
        }
    }
    for w in report::warnings(&meta, &backend, &speed_results) {
        println!("⚠  {}", w.replace('`', ""));
    }
    println!("📄 {}", out_dir.join("summary.md").display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_budget, utc_stamps};
    use std::time::Duration;

    #[test]
    fn utc_stamps_are_correct() {
        assert_eq!(utc_stamps(0).0, "19700101-000000");
        // 2026-12-16 15:04:05 UTC
        assert_eq!(utc_stamps(1_797_433_445), ("20261216-150405".to_string(), "2026-12-16 15:04".to_string()));
        // 29 de febrero bisiesto
        assert_eq!(utc_stamps(1_709_164_800).1, "2024-02-29 00:00");
    }

    #[test]
    fn budget_units() {
        assert_eq!(parse_budget("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_budget("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_budget("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_budget("45").unwrap(), Duration::from_secs(2700));
        assert!(parse_budget("0").is_err());
        assert!(parse_budget("mucho").is_err());
    }
}
