//! Lo que recibe cada agente en su primer turno: system prompt, tools, parámetros de muestreo y
//! el mensaje de usuario inicial. `oai chat` (orquestador y subagentes), `oai agent-spec` y el
//! banco de modelos usan estas funciones, así el banco mide exactamente lo que ve el harness.

use crate::config::HarnessConfig;
use crate::core::orchestrator::build_manager_system_prompt;
use crate::tools::{get_tools_schema, runtime_os_shell_hint};
use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct AgentSpec {
    pub agent: String,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: usize,
    pub extra_body: Option<Value>,
    pub system_prompt: String,
    pub os_hint: &'static str,
    pub tools: Vec<Value>,
}

pub fn agent_spec(config: &HarnessConfig, workspace: &Path, agent: &str) -> Result<AgentSpec> {
    let a = config
        .agents
        .get(agent)
        .ok_or_else(|| anyhow!("Agente `{}` no existe", agent))?;
    let system_prompt = if agent == "ti_manager" {
        build_manager_system_prompt(config, workspace)
    } else {
        a.system_prompt.clone()
    };
    Ok(AgentSpec {
        agent: agent.to_string(),
        model: a.model.clone(),
        temperature: a.temperature,
        max_tokens: a.max_tokens,
        extra_body: a.effective_extra_body(),
        system_prompt,
        os_hint: runtime_os_shell_hint(),
        tools: get_tools_schema(&a.allowed_tools),
    })
}

/// Mensaje de usuario con el que el TI Manager recibe cada objetivo.
pub fn manager_user_message(workspace: &Path, user_goal: &str) -> String {
    format!("Workspace activo: {}\n\nObjetivo del Usuario:\n{}", workspace.display(), user_goal)
}

/// Mensaje de usuario con el que arranca un subagente efímero.
pub fn subagent_user_message(workspace: &Path, skills_block: &str, hints: Option<&str>, task_brief: &str) -> String {
    match hints {
        Some(hints) if !hints.trim().is_empty() => format!(
            "Directorio de trabajo: {}\n{}\n{}\n\nContexto adicional proporcionado por el TI Manager:\n{}\n\nTarea Asignada:\n{}",
            workspace.display(),
            runtime_os_shell_hint(),
            skills_block,
            hints,
            task_brief
        ),
        _ => format!(
            "Directorio de trabajo: {}\n{}\n{}\n\nTarea Asignada:\n{}",
            workspace.display(),
            runtime_os_shell_hint(),
            skills_block,
            task_brief
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_message_matches_legacy_layout() {
        let ws = Path::new("/ws");
        let plain = subagent_user_message(ws, "", None, "haz X");
        assert_eq!(plain, format!("Directorio de trabajo: /ws\n{}\n\n\nTarea Asignada:\nhaz X", runtime_os_shell_hint()));
        // Pistas vacías equivalen a no tener pistas
        assert_eq!(subagent_user_message(ws, "", Some("  "), "haz X"), plain);
        let hinted = subagent_user_message(ws, "SK", Some("usa foo"), "haz X");
        assert!(hinted.contains("\nSK\n\nContexto adicional proporcionado por el TI Manager:\nusa foo\n\nTarea Asignada:\nhaz X"));
    }

    #[test]
    fn manager_message_layout() {
        assert_eq!(
            manager_user_message(Path::new("/ws"), "arregla"),
            "Workspace activo: /ws\n\nObjetivo del Usuario:\narregla"
        );
    }

    #[test]
    fn spec_uses_manager_prompt_and_agent_tools() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/config.t480.yaml");
        let cfg = HarnessConfig::load_from_file(&p).expect("config t480 válida");
        let ws = Path::new("/ws");
        let mgr = agent_spec(&cfg, ws, "ti_manager").unwrap();
        assert_eq!(mgr.system_prompt, build_manager_system_prompt(&cfg, ws));
        let explorer = agent_spec(&cfg, ws, "explorer").unwrap();
        assert_eq!(explorer.system_prompt, cfg.agents["explorer"].system_prompt);
        assert_eq!(explorer.tools.len(), cfg.agents["explorer"].allowed_tools.len());
        assert!(agent_spec(&cfg, ws, "no_existe").is_err());
    }
}
