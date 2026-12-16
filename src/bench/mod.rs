//! `oai bench`: elige el mejor modelo para cada agente de `oai chat` con los modelos que el
//! servidor del usuario ya sirve, midiendo en su propia máquina. Diseño: docs/oai-bench-design.md.
//!
//! Etapa implementada: descubrimiento (backend, hardware, contexto real) y velocidad por modelo.

mod backend;
mod hw;
mod report;
mod speed;

use crate::config::HarnessConfig;
use crate::core::agent_spec::agent_spec;
use crate::core::client::LlamaClient;
use anyhow::{bail, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(clap::Args, Debug, Clone)]
pub struct BenchArgs {
    /// Modelos a evaluar, separados por comas (por defecto: todos los que lista el servidor)
    #[arg(long, value_delimiter = ',')]
    pub models: Vec<String>,
    /// Velocidad de generación mínima para considerar un modelo usable (tok/s)
    #[arg(long, default_value_t = 3.0)]
    pub min_tps: f64,
    /// Duración máxima aceptable de un turno típico del agente (segundos)
    #[arg(long, default_value_t = 120.0)]
    pub max_turn_secs: f64,
    /// Agente cuyo system prompt y tools se usan para medir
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

pub async fn run_bench(config: &HarnessConfig, workspace: &Path, args: &BenchArgs) -> Result<()> {
    let epoch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (dir_stamp, human_stamp) = utc_stamps(epoch);
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| workspace.join(".harness").join("bench").join(&dir_stamp));
    fs::create_dir_all(&out_dir).with_context(|| format!("No se pudo crear {}", out_dir.display()))?;

    let spec = agent_spec(config, workspace, &args.agent)?;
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

    let meta = report::RunMeta {
        started_utc: human_stamp,
        oai_version: env!("CARGO_PKG_VERSION").to_string(),
        server: base_url.clone(),
        agent: args.agent.clone(),
        context_budget: config.context_budget.max_context_tokens,
    };
    fs::write(
        out_dir.join("run.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "meta": meta, "hardware": hw, "backend": backend,
            "limits": { "min_tps": args.min_tps, "max_turn_secs": args.max_turn_secs },
        }))?,
    )?;

    println!("⏱  Velocidad con el prompt real de `{}` ({} modelos)…", args.agent, models.len());
    let load_timeout = Duration::from_secs(config.server.timeout_seconds.clamp(60, 1800));
    let mut jsonl = OpenOptions::new().create(true).append(true).open(out_dir.join("speed.jsonl"))?;
    let probe = speed::Probe {
        client: &client,
        backend: &backend,
        base_url: &base_url,
        spec: &spec,
        workspace,
        limits,
        load_timeout,
    };
    let mut results = Vec::new();
    for model in &models {
        let r = speed::measure(&probe, model).await;
        println!("{}", report::console_line(&r));
        writeln!(jsonl, "{}", serde_json::to_string(&r)?)?;
        results.push(r);
    }

    let summary = report::render_summary(&meta, &hw, &backend, limits, &results);
    fs::write(out_dir.join("summary.md"), &summary)?;
    let viable = results.iter().filter(|r| r.viable).count();
    println!("\n{} de {} modelos son viables en esta máquina.", viable, results.len());
    for w in report::warnings(&meta, &backend, &results) {
        println!("⚠  {}", w.replace('`', ""));
    }
    println!("📄 {}", out_dir.join("summary.md").display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::utc_stamps;

    #[test]
    fn utc_stamps_are_correct() {
        assert_eq!(utc_stamps(0).0, "19700101-000000");
        // 2026-12-16 15:04:05 UTC
        assert_eq!(utc_stamps(1_797_433_445), ("20261216-150405".to_string(), "2026-12-16 15:04".to_string()));
        // 29 de febrero bisiesto
        assert_eq!(utc_stamps(1_709_164_800).1, "2024-02-29 00:00");
    }
}
