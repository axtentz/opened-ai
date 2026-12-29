//! Etapa 3: un modelo por rol a partir de la criba, y el perfil listo para `oai --profile`.

use super::quality::CaseResult;
use crate::config::{user_config_dirs, HarnessConfig};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Resultado agregado de un (modelo, rol).
#[derive(Debug, Clone, Serialize)]
pub struct RoleScore {
    pub model: String,
    pub role: String,
    pub passed: usize,
    pub run: usize,
    pub total: usize,
    pub secs: f64,
}

impl RoleScore {
    pub fn score(&self) -> f64 {
        if self.run == 0 { 0.0 } else { self.passed as f64 / self.run as f64 }
    }
    /// Éxitos por minuto de reloj: calidad y velocidad en una sola cifra.
    pub fn per_min(&self) -> f64 {
        if self.secs <= 0.0 { 0.0 } else { self.passed as f64 * 60.0 / self.secs }
    }
    pub fn secs_per_case(&self) -> f64 {
        if self.run == 0 { 0.0 } else { self.secs / self.run as f64 }
    }
    pub fn complete(&self) -> bool {
        self.run >= self.total
    }
}

pub fn aggregate(results: &[CaseResult], totals: &BTreeMap<String, usize>, reps: u32) -> Vec<RoleScore> {
    let mut map: BTreeMap<(String, String), RoleScore> = BTreeMap::new();
    for r in results {
        let e = map.entry((r.model.clone(), r.role.clone())).or_insert_with(|| RoleScore {
            model: r.model.clone(),
            role: r.role.clone(),
            passed: 0,
            run: 0,
            total: totals.get(&r.role).copied().unwrap_or(0) * reps as usize,
            secs: 0.0,
        });
        e.run += 1;
        e.passed += usize::from(r.pass);
        e.secs += r.secs;
    }
    map.into_values().collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct Assignment {
    pub role: String,
    pub model: String,
    pub score: f64,
    pub passed: usize,
    pub run: usize,
    pub per_min: f64,
    pub below_min: bool,
    pub reason: String,
}

/// Por rol: entre los modelos a un caso o menos del mejor, gana el de más éxitos por minuto.
/// Con 10-15 casos, un acierto de diferencia no es significativo. Si el modelo del TI Manager
/// está en ese grupo se prefiere: evita cambiar de modelo en cada delegación.
pub fn assign(roles: &[String], scores: &[RoleScore], min_score: f64) -> Vec<Assignment> {
    let mut out: Vec<Assignment> = Vec::new();
    let mut ordered: Vec<&String> = roles.iter().filter(|r| r.as_str() == "ti_manager").collect();
    ordered.extend(roles.iter().filter(|r| r.as_str() != "ti_manager"));
    let mut manager_model: Option<String> = None;

    for role in ordered {
        let cands: Vec<&RoleScore> = scores.iter().filter(|s| &s.role == role && s.run > 0).collect();
        let Some(best) = cands.iter().map(|s| s.score()).reduce(f64::max) else { continue };
        let tol = cands.iter().map(|s| 1.0 / s.run as f64).fold(0.0, f64::max) + 1e-9;
        let mut pool: Vec<&RoleScore> = cands.iter().copied().filter(|s| s.score() >= best - tol).collect();
        // Si alguno alcanza el mínimo, los que no lo alcanzan salen del grupo
        if pool.iter().any(|s| s.score() >= min_score) {
            pool.retain(|s| s.score() >= min_score);
        }
        pool.sort_by(|a, b| b.per_min().total_cmp(&a.per_min()));
        let fastest = pool[0];
        let (chosen, reason) = match manager_model.as_ref().and_then(|m| pool.iter().find(|s| &s.model == m)) {
            Some(same) if same.model != fastest.model => (
                *same,
                format!("empata con el más rápido (`{}`) y es el modelo del TI Manager: evita cambiar de modelo al delegar", fastest.model),
            ),
            _ if pool.len() > 1 => (fastest, format!("el más rápido entre {} modelos de calidad equivalente", pool.len())),
            _ => (fastest, "la mejor calidad en este rol".to_string()),
        };
        if role == "ti_manager" {
            manager_model = Some(chosen.model.clone());
        }
        out.push(Assignment {
            role: role.clone(),
            model: chosen.model.clone(),
            score: chosen.score(),
            passed: chosen.passed,
            run: chosen.run,
            per_min: chosen.per_min(),
            below_min: chosen.score() < min_score,
            reason,
        });
    }
    out
}

/// Escribe `config.<nombre>.yaml` donde `oai --profile <nombre>` lo busca, partiendo de la config
/// efectiva y cambiando solo el modelo de cada rol evaluado.
pub fn write_profile(
    base: &HarnessConfig,
    assignments: &[Assignment],
    served: &[String],
    name: &str,
    force: bool,
    header: &str,
) -> Result<(PathBuf, Vec<String>)> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("Nombre de perfil inválido `{}`: usa letras, números, `-` o `_`", name);
    }
    let dir = user_config_dirs().into_iter().next().context("No hay carpeta de configuración de usuario")?;
    let path = dir.join(format!("config.{}.yaml", name));
    if path.exists() && !force {
        bail!("Ya existe {} (usa --force para reemplazarlo)", path.display());
    }
    let mut cfg = base.clone();
    let mut notes = Vec::new();
    let manager = assignments.iter().find(|a| a.role == "ti_manager").map(|a| a.model.clone());
    for a in assignments {
        if let Some(agent) = cfg.agents.get_mut(&a.role) {
            agent.model = a.model.clone();
        }
    }
    // Roles sin suite: conservan su modelo si el servidor lo sirve; si no, usan el del manager
    for (name, agent) in cfg.agents.iter_mut() {
        if assignments.iter().any(|a| &a.role == name) || served.contains(&agent.model) {
            continue;
        }
        if let Some(m) = &manager {
            notes.push(format!("`{}` no tiene suite y su modelo `{}` no está servido: usa `{}`", name, agent.model, m));
            agent.model = m.clone();
        }
    }
    // Vía JSON para que las claves salgan ordenadas (los HashMap no tienen orden estable)
    let value = serde_json::to_value(&cfg)?;
    let yaml = serde_yaml::to_string(&value)?;
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&path, format!("{}\n{}", header, yaml))?;
    if let Err(e) = HarnessConfig::load_from_file(&path) {
        let _ = std::fs::remove_file(&path);
        bail!("El perfil generado no es una config válida (no se guardó): {:#}", e);
    }
    Ok((path, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rs(model: &str, role: &str, passed: usize, run: usize, secs: f64) -> RoleScore {
        RoleScore { model: model.into(), role: role.into(), passed, run, total: run, secs }
    }

    #[test]
    fn picks_fastest_among_equivalent_and_prefers_manager_model() {
        let roles = vec!["ti_manager".to_string(), "explorer".to_string()];
        let scores = vec![
            rs("grande", "ti_manager", 12, 13, 260.0),
            rs("chico", "ti_manager", 9, 13, 60.0),
            // explorer: "rapido" y "grande" empatan dentro de 1 caso; "grande" es el del manager
            rs("grande", "explorer", 11, 12, 200.0),
            rs("rapido", "explorer", 12, 12, 50.0),
        ];
        let a = assign(&roles, &scores, 0.8);
        assert_eq!(a[0].role, "ti_manager");
        assert_eq!(a[0].model, "grande", "chico está a 3 casos y bajo el mínimo");
        assert_eq!(a[1].model, "grande");
        assert!(a[1].reason.contains("TI Manager"));
    }

    #[test]
    fn flags_roles_where_nobody_reaches_the_minimum() {
        let roles = vec!["qa_tester".to_string()];
        let scores = vec![rs("a", "qa_tester", 6, 12, 100.0), rs("b", "qa_tester", 4, 12, 10.0)];
        let a = assign(&roles, &scores, 0.8);
        assert_eq!(a[0].model, "a");
        assert!(a[0].below_min);
    }

    #[test]
    fn generated_profile_round_trips_as_valid_config() {
        let base = HarnessConfig::load_from_file(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/config.t480.yaml")).unwrap();
        let value = serde_json::to_value(&base).unwrap();
        let yaml = serde_yaml::to_string(&value).unwrap();
        let tmp = std::env::temp_dir().join(format!("oai-bench-profile-{}.yaml", std::process::id()));
        std::fs::write(&tmp, yaml).unwrap();
        let back = HarnessConfig::load_from_file(&tmp);
        let _ = std::fs::remove_file(&tmp);
        let back = back.expect("el YAML serializado debe volver a cargar");
        assert_eq!(back.agents.len(), base.agents.len());
        assert_eq!(back.agents["ti_manager"].model, base.agents["ti_manager"].model);
    }
}
