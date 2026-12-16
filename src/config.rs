use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub context_budget: ContextBudgetConfig,
    #[serde(default)]
    pub permissions: PermissionsConfig,
    #[serde(default)]
    pub serve: ServeConfig,
    /// Comando de verificación por defecto para agentes que editan (ej. `cargo check`).
    /// Si pasa, el subagente queda `COMPLETED_VERIFIED`; si falla, recibe el error para corregir.
    #[serde(default)]
    pub verify_command: Option<String>,
    pub agents: HashMap<String, AgentConfig>,
    #[serde(skip)]
    pub loaded_from: Option<PathBuf>,
}

fn d_base_url() -> String {
    "http://127.0.0.1:8080/v1".into()
}
fn d_timeout() -> u64 {
    600
}
fn d_idle() -> u64 {
    180
}
fn d_retries() -> u32 {
    3
}
fn d_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "d_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub slots_url: String,
    #[serde(default)]
    pub api_key: String,
    /// Espera máxima hasta el primer token (incluye hot-swap y prefill).
    #[serde(default = "d_timeout", alias = "timeout_secs")]
    pub timeout_seconds: u64,
    /// Silencio máximo entre chunks SSE una vez iniciado el streaming.
    #[serde(default = "d_idle")]
    pub stream_idle_timeout_seconds: u64,
    /// Reintentos ante errores transitorios (conexión, 429, 5xx durante el swap de llama-swap).
    #[serde(default = "d_retries")]
    pub max_retries: u32,
    #[serde(default = "d_true", alias = "use_slots_cache")]
    pub enable_slot_caching: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            base_url: d_base_url(),
            slots_url: String::new(),
            api_key: String::new(),
            timeout_seconds: d_timeout(),
            stream_idle_timeout_seconds: d_idle(),
            max_retries: d_retries(),
            enable_slot_caching: true,
        }
    }
}

fn d_max_ctx() -> usize {
    32768
}
fn d_soft() -> usize {
    24576
}
fn d_shell_chars() -> usize {
    4000
}
fn d_shell_timeout() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextBudgetConfig {
    #[serde(default = "d_max_ctx")]
    pub max_context_tokens: usize,
    #[serde(default = "d_soft")]
    pub soft_limit_tokens: usize,
    #[serde(default = "d_true")]
    pub strip_historical_thinking: bool,
    #[serde(default = "d_shell_chars")]
    pub max_shell_output_chars: usize,
    /// Timeout por defecto de `shell_exec` (el modelo puede pedir hasta 4x con `timeout_secs`).
    #[serde(default = "d_shell_timeout")]
    pub shell_timeout_seconds: u64,
    #[serde(default = "d_true")]
    pub auto_git_checkpoint: bool,
    /// Traza JSONL de eventos en `.harness/traces/`.
    #[serde(default = "d_true")]
    pub trace: bool,
}

impl Default for ContextBudgetConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: d_max_ctx(),
            soft_limit_tokens: d_soft(),
            strip_historical_thinking: true,
            max_shell_output_chars: d_shell_chars(),
            shell_timeout_seconds: d_shell_timeout(),
            auto_git_checkpoint: true,
            trace: true,
        }
    }
}

fn d_mode() -> String {
    "auto".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsConfig {
    /// `auto` (pregunta solo lo peligroso) · `ask` (pregunta shell y escrituras) ·
    /// `read_only` · `yolo` (nunca pregunta; sigue bloqueando la lista destructiva).
    #[serde(default = "d_mode")]
    pub mode: String,
    /// Regex extra que siempre se bloquean.
    #[serde(default)]
    pub deny_commands: Vec<String>,
    /// Regex extra que piden aprobación en modo `auto`.
    #[serde(default)]
    pub ask_commands: Vec<String>,
    /// Directorios absolutos legibles fuera del workspace (además de cachés de dependencias).
    #[serde(default)]
    pub extra_read_paths: Vec<PathBuf>,
    /// Hosts privados/LAN que `web_rag` puede consultar (por defecto se bloquean: anti-SSRF).
    #[serde(default)]
    pub allowed_private_hosts: Vec<String>,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            mode: d_mode(),
            deny_commands: Vec::new(),
            ask_commands: Vec::new(),
            extra_read_paths: Vec::new(),
            allowed_private_hosts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    /// Token Bearer requerido por `oai serve` (también `OPENED_AI_SERVE_TOKEN`).
    /// Obligatorio si se escucha fuera de loopback.
    #[serde(default)]
    pub api_token: Option<String>,
    /// Orígenes de navegador permitidos (CORS). Vacío = ningún navegador.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

fn d_temp() -> f32 {
    0.2
}
fn d_max_tokens() -> usize {
    2048
}
fn d_iters() -> usize {
    12
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(default)]
    pub role: String,
    pub model: String,
    #[serde(default = "d_true")]
    pub disposable_context: bool,
    #[serde(default = "d_temp")]
    pub temperature: f32,
    #[serde(default = "d_max_tokens")]
    pub max_tokens: usize,
    #[serde(default = "d_iters")]
    pub max_iterations: usize,
    /// `0` desactiva el razonamiento (`chat_template_kwargs.enable_thinking=false`).
    /// Otros valores son informativos; usa `extra_body` para parámetros propios del backend.
    #[serde(default)]
    pub reasoning_budget: Option<usize>,
    #[serde(default)]
    pub auto_compact_context: Option<bool>,
    #[serde(default)]
    pub compact_threshold_tokens: Option<usize>,
    /// Contexto máximo de este agente en tokens (por defecto `context_budget.max_context_tokens`).
    /// Útil cuando cada modelo se sirve con un `-c` distinto (modelos pequeños, Router Mode).
    #[serde(default)]
    pub max_context_tokens: Option<usize>,
    #[serde(default)]
    pub max_report_chars: Option<usize>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub system_prompt: String,
    /// Sobrescribe `verify_command` global para este agente (`""` lo desactiva).
    #[serde(default)]
    pub verify_command: Option<String>,
    /// Campos extra que se fusionan en el body de `/chat/completions` (top_k, min_p, etc.).
    #[serde(default)]
    pub extra_body: Option<Value>,
}

impl AgentConfig {
    /// Límite de contexto configurado para este agente (sin consultar al servidor).
    pub fn context_limit(&self, global: usize) -> usize {
        self.max_context_tokens.filter(|&n| n > 0).unwrap_or(global)
    }

    /// Body extra efectivo (incluye la traducción de `reasoning_budget: 0`).
    pub fn effective_extra_body(&self) -> Option<Value> {
        let mut body = self.extra_body.clone().unwrap_or(Value::Null);
        if self.reasoning_budget == Some(0) {
            if !body.is_object() {
                body = serde_json::json!({});
            }
            body["chat_template_kwargs"]["enable_thinking"] = Value::Bool(false);
        }
        if body.is_object() {
            Some(body)
        } else {
            None
        }
    }
}

impl HarnessConfig {
    /// Carga la configuración por orden de prioridad:
    /// `--config` / `OPENED_AI_CONFIG` → (si el workspace es de confianza) `.harness/config*`,
    /// `config/config.local*`, `opened-ai.y(a)ml` → config de usuario → plantilla junto al binario.
    /// Los candidatos implícitos que no parsean se saltan con aviso (no abortan).
    pub fn load_for_workspace(
        custom_path: Option<&Path>,
        workspace: Option<&Path>,
        trusted_workspace: bool,
    ) -> Result<Self> {
        let mut cfg = Self::load_base(custom_path, workspace, trusted_workspace)?;
        if trusted_workspace {
            if let Some(ws) = workspace {
                cfg.apply_project_overlay(ws)?;
            }
        }
        Ok(cfg)
    }

    /// Overlay mínimo por proyecto (`.harness/project.yaml`): ajustes que dependen del repo
    /// sin duplicar toda la config global. Hoy: `verify_command`.
    fn apply_project_overlay(&mut self, workspace: &Path) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ProjectOverlay {
            #[serde(default)]
            verify_command: Option<String>,
        }
        let path = workspace.join(".harness").join("project.yaml");
        let Ok(raw) = fs::read_to_string(&path) else {
            return Ok(());
        };
        let overlay: ProjectOverlay =
            serde_yaml::from_str(&raw).with_context(|| format!("Error parseando {:?}", path))?;
        if overlay.verify_command.is_some() {
            self.verify_command = overlay.verify_command;
        }
        Ok(())
    }

    fn load_base(
        custom_path: Option<&Path>,
        workspace: Option<&Path>,
        trusted_workspace: bool,
    ) -> Result<Self> {
        if let Some(p) = custom_path {
            if !p.exists() {
                anyhow::bail!("No se encontró el archivo de configuración especificado: {:?}", p);
            }
            return Self::load_from_file(p);
        }

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let candidates = collect_config_candidates(workspace, &cwd, trusted_workspace);
        let mut skipped: Vec<String> = Vec::new();

        for (path, explicit) in &candidates {
            if !path.exists() {
                continue;
            }
            match Self::load_from_file(path) {
                Ok(cfg) => {
                    for s in &skipped {
                        eprintln!("[oai] Config ignorada: {}", s);
                    }
                    return Ok(cfg);
                }
                Err(e) if *explicit => return Err(e),
                Err(e) => skipped.push(format!("{} ({:#})", path.display(), e)),
            }
        }

        anyhow::bail!(
            "No se encontró una config válida de Opened-AI. Ejecuta `install.sh`/`install.ps1` o usa `--config`.\nCandidatas inválidas: {:?}",
            skipped
        )
    }

    pub(crate) fn load_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).with_context(|| format!("No se pudo leer {:?}", path))?;
        let mut cfg: HarnessConfig = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            serde_json::from_str(&raw).with_context(|| format!("Error parseando JSON en {:?}", path))?
        } else {
            serde_yaml::from_str(&raw).with_context(|| format!("Error parseando YAML en {:?}", path))?
        };
        cfg.loaded_from = Some(
            fs::canonicalize(path)
                .map(|p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\")))
                .unwrap_or_else(|_| path.to_path_buf()),
        );
        normalize_server_urls(&mut cfg);
        apply_env_server_overrides(&mut cfg);
        cfg.validate().with_context(|| format!("Config inválida en {:?}", path))?;
        Ok(cfg)
    }

    /// Validación estructural: falla temprano con mensajes accionables en vez de degradar en silencio.
    pub fn validate(&self) -> Result<()> {
        let known = crate::tools::ALL_TOOLS;
        let mut errors: Vec<String> = Vec::new();
        if !self.agents.contains_key("ti_manager") {
            errors.push("falta el agente obligatorio `ti_manager`".into());
        }
        let mut names: Vec<&String> = self.agents.keys().collect();
        names.sort();
        for name in names {
            let a = &self.agents[name];
            if a.model.trim().is_empty() {
                errors.push(format!("agente `{}`: `model` vacío", name));
            }
            if a.max_iterations == 0 && name != "ti_manager" {
                errors.push(format!(
                    "agente `{}`: `max_iterations: 0` (ilimitado) solo se admite en `ti_manager`; los subagentes necesitan un tope (p. ej. 12)",
                    name
                ));
            }
            for t in &a.allowed_tools {
                if !known.contains(&t.as_str()) {
                    errors.push(format!(
                        "agente `{}`: herramienta desconocida `{}` (válidas: {})",
                        name,
                        t,
                        known.join(", ")
                    ));
                }
            }
            let ctx = a.context_limit(self.context_budget.max_context_tokens);
            if a.max_tokens >= ctx {
                errors.push(format!(
                    "agente `{}`: max_tokens ({}) >= max_context_tokens ({})",
                    name, a.max_tokens, ctx
                ));
            }
        }
        if self.context_budget.soft_limit_tokens > self.context_budget.max_context_tokens {
            errors.push("context_budget.soft_limit_tokens > max_context_tokens".into());
        }
        if crate::core::sandbox::PermissionMode::parse(&self.permissions.mode).is_none() {
            errors.push(format!(
                "permissions.mode `{}` inválido (auto | ask | read_only | yolo)",
                self.permissions.mode
            ));
        }
        for re in self.permissions.deny_commands.iter().chain(&self.permissions.ask_commands) {
            if regex::Regex::new(re).is_err() {
                errors.push(format!("permissions: regex inválida `{}`", re));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(" - {}", errors.join("\n - "))
        }
    }

    /// Sobreescribe `server.base_url` y `server.slots_url` a partir de un host, IP o URL (`--server`).
    pub fn apply_server_override(&mut self, raw: &str) {
        let root = normalize_server_root(raw);
        if root.is_empty() {
            return;
        }
        self.server.base_url = format!("{}/v1", root);
        self.server.slots_url = format!("{}/slots", root);
    }

    /// Directorios legibles fuera del workspace (config + defaults de cachés de dependencias).
    pub fn extra_read_dirs(&self) -> Vec<PathBuf> {
        let mut v = crate::core::sandbox::default_extra_read_dirs();
        v.extend(self.permissions.extra_read_paths.iter().cloned());
        v
    }
}

/// ¿El workspace trae configuración o skills propias? (para decidir si preguntar confianza)
pub fn workspace_has_local_overrides(workspace: &Path) -> bool {
    WORKSPACE_CONFIG_FILES.iter().any(|rel| workspace.join(rel).exists())
        || workspace.join("config/config.yaml").exists()
        || workspace.join(".harness").join("skills").exists()
        || workspace.join("skills").exists()
        || workspace.join(".harness").join("MEMORY.md").exists()
        || workspace.join(".harness").join("project.yaml").exists()
}

const WORKSPACE_CONFIG_FILES: &[&str] = &[
    ".harness/config.local.yml",
    ".harness/config.local.yaml",
    ".harness/config.local.json",
    ".harness/config.yml",
    ".harness/config.yaml",
    ".harness/config.json",
    "config/config.local.yml",
    "config/config.local.yaml",
    "config/config.local.json",
    "opened-ai.yml",
    "opened-ai.yaml",
    "opened-ai.json",
];

/// Devuelve `(ruta, explícita)`; las explícitas (env var) propagan su error de parseo.
fn collect_config_candidates(
    workspace: Option<&Path>,
    cwd: &Path,
    trusted_workspace: bool,
) -> Vec<(PathBuf, bool)> {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();

    for var in ["OPENED_AI_CONFIG", "LLAMA_HARNESS_CONFIG"] {
        if let Ok(env_cfg) = std::env::var(var) {
            let trimmed = env_cfg.trim();
            if !trimmed.is_empty() {
                candidates.push((PathBuf::from(trimmed), true));
                break;
            }
        }
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(ws) = workspace {
        roots.push(ws.to_path_buf());
    }
    if roots.first().map(|p| p.as_path()) != Some(cwd) {
        roots.push(cwd.to_path_buf());
    }

    // 1) Overrides de proyecto: solo si el usuario confió en el workspace
    if trusted_workspace {
        for root in &roots {
            for rel in WORKSPACE_CONFIG_FILES {
                candidates.push((root.join(rel), false));
            }
        }
    }

    // 2) Configuración global de usuario
    for dir in user_config_dirs() {
        for file in [
            "config.local.yml",
            "config.local.yaml",
            "config.local.json",
            "config.yml",
            "config.yaml",
            "config.json",
        ] {
            candidates.push((dir.join(file), false));
        }
    }

    // 3) Plantilla del repo (solo con confianza) o junto al binario
    if trusted_workspace {
        for root in &roots {
            candidates.push((root.join("config/config.yaml"), false));
            candidates.push((root.join("config/config.yml"), false));
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    for rel in ["config/config.yml", "config/config.yaml", "config.yml", "config.yaml"] {
        candidates.push((exe_dir.join(rel), false));
    }

    candidates
}

pub fn user_config_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for app_dir in ["opened-ai", "llama-harness"] {
        #[cfg(windows)]
        {
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                if !local.is_empty() {
                    dirs.push(PathBuf::from(local).join(app_dir));
                }
            }
            if let Ok(roaming) = std::env::var("APPDATA") {
                if !roaming.is_empty() {
                    dirs.push(PathBuf::from(roaming).join(app_dir));
                }
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                dirs.push(PathBuf::from(xdg).join(app_dir));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                dirs.push(PathBuf::from(home).join(".config").join(app_dir));
            }
        }
    }
    dirs
}

/// Resuelve un perfil con nombre (`--profile t480` / `OPENED_AI_PROFILE`) a
/// `config.<nombre>.yaml|yml|json` en la carpeta de usuario o en `config/` junto al binario.
/// No se buscan perfiles dentro del workspace: un repo ajeno no debe poder elegir tu config.
pub fn resolve_profile(name: &str) -> Result<PathBuf> {
    let name = name.trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        anyhow::bail!("Perfil inválido `{}`: usa solo letras, números, `-` o `_`", name);
    }
    let mut dirs = user_config_dirs();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        dirs.push(exe_dir.join("config"));
        dirs.push(exe_dir);
    }
    let mut searched = Vec::new();
    for dir in dirs {
        for ext in ["yaml", "yml", "json"] {
            let candidate = dir.join(format!("config.{}.{}", name, ext));
            if candidate.exists() {
                return Ok(candidate);
            }
            searched.push(candidate.display().to_string());
        }
    }
    anyhow::bail!("No se encontró el perfil `{}`. Buscado en:\n  {}", name, searched.join("\n  "))
}

fn first_non_empty_env(names: &[&str]) -> Option<String> {
    for n in names {
        if let Ok(val) = std::env::var(n) {
            let trimmed = val.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn normalize_server_root(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/v1").unwrap_or(trimmed).trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.contains(':') {
        format!("http://{}", trimmed)
    } else {
        format!("http://{}:8080", trimmed)
    }
}

fn is_loopback_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("://127.0.0.1") || lower.contains("://localhost") || lower.contains("://[::1]")
}

fn normalize_server_urls(cfg: &mut HarnessConfig) {
    let root = normalize_server_root(&cfg.server.base_url);
    if !root.is_empty() {
        cfg.server.base_url = format!("{}/v1", root);
        let slots_trimmed = cfg.server.slots_url.trim().trim_end_matches('/');
        if slots_trimmed.is_empty() || (is_loopback_url(slots_trimmed) && !is_loopback_url(&root)) {
            cfg.server.slots_url = format!("{}/slots", root);
        }
    }
}

fn apply_env_server_overrides(cfg: &mut HarnessConfig) {
    if let Some(clean) = first_non_empty_env(&["OPENED_AI_BASE_URL", "LLAMA_HARNESS_BASE_URL"]) {
        cfg.apply_server_override(&clean);
    } else if let Some(clean) = first_non_empty_env(&["OPENED_AI_HOST", "LLAMA_HARNESS_HOST"]) {
        cfg.apply_server_override(&clean);
    }
    if let Some(key) = first_non_empty_env(&["OPENED_AI_API_KEY"]) {
        cfg.server.api_key = key;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> HarnessConfig {
        serde_yaml::from_str(
            "agents:\n  ti_manager:\n    model: m\n    allowed_tools: [delegate_subagent]\n",
        )
        .unwrap()
    }

    #[test]
    fn minimal_config_gets_sane_defaults_and_aliases() {
        let cfg = sample_config();
        assert_eq!(cfg.server.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(cfg.server.timeout_seconds, 600);
        assert!(cfg.validate().is_ok());

        let readme: HarnessConfig = serde_yaml::from_str(
            "server:\n  base_url: \"http://127.0.0.1:8080/v1\"\n  timeout_secs: 120\n  use_slots_cache: false\nagents:\n  ti_manager:\n    model: m\n",
        )
        .unwrap();
        assert_eq!(readme.server.timeout_seconds, 120);
        assert!(!readme.server.enable_slot_caching);
    }

    #[test]
    fn validation_rejects_typos_unknown_tools_and_missing_manager() {
        assert!(serde_yaml::from_str::<HarnessConfig>(
            "server:\n  timeout_secondz: 1\nagents:\n  ti_manager:\n    model: m\n"
        )
        .is_err());
        let bad_tool: HarnessConfig = serde_yaml::from_str(
            "agents:\n  ti_manager:\n    model: m\n    allowed_tools: [grep_search]\n",
        )
        .unwrap();
        let err = bad_tool.validate().unwrap_err().to_string();
        assert!(err.contains("grep_search"), "{}", err);
        let no_mgr: HarnessConfig =
            serde_yaml::from_str("agents:\n  explorer:\n    model: m\n").unwrap();
        assert!(no_mgr.validate().is_err());
    }

    #[test]
    fn reasoning_budget_zero_disables_thinking_in_extra_body() {
        let a: AgentConfig = serde_yaml::from_str(
            "model: m\nreasoning_budget: 0\nextra_body:\n  top_k: 20\n",
        )
        .unwrap();
        let body = a.effective_extra_body().unwrap();
        assert_eq!(body["top_k"], 20);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn per_agent_context_limit_overrides_global_in_validation() {
        let mut cfg = sample_config();
        cfg.context_budget.max_context_tokens = 16384;
        cfg.context_budget.soft_limit_tokens = 10000;
        let a = cfg.agents.values_mut().next().unwrap();
        a.max_tokens = 4096;
        a.max_context_tokens = Some(8192);
        assert_eq!(a.context_limit(16384), 8192);
        assert!(cfg.validate().is_ok());
        let a = cfg.agents.values_mut().next().unwrap();
        a.max_tokens = 8192;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("max_tokens (8192) >= max_context_tokens (8192)"), "{}", err);
        // Sin override se usa el global
        let a: AgentConfig = serde_yaml::from_str("model: m\n").unwrap();
        assert_eq!(a.context_limit(16384), 16384);
    }

    #[test]
    fn server_override_normalizes_host_and_urls() {
        let mut cfg = sample_config();
        cfg.apply_server_override("192.168.18.10");
        assert_eq!(cfg.server.base_url, "http://192.168.18.10:8080/v1");
        assert_eq!(cfg.server.slots_url, "http://192.168.18.10:8080/slots");
        cfg.apply_server_override("http://100.118.52.119:9000/");
        assert_eq!(cfg.server.base_url, "http://100.118.52.119:9000/v1");
        cfg.apply_server_override("https://ia.ejemplo.net/v1/");
        assert_eq!(cfg.server.base_url, "https://ia.ejemplo.net/v1");
        assert_eq!(cfg.server.slots_url, "https://ia.ejemplo.net/slots");

        let mut cfg2 = sample_config();
        cfg2.server.base_url = "http://192.168.18.10:8080".to_string();
        cfg2.server.slots_url = "http://127.0.0.1:8080/slots".to_string();
        normalize_server_urls(&mut cfg2);
        assert_eq!(cfg2.server.slots_url, "http://192.168.18.10:8080/slots");
    }

    #[test]
    fn shipped_config_template_is_valid() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/config.yaml");
        let cfg = HarnessConfig::load_from_file(&p).expect("config/config.yaml debe ser válida");
        assert!(cfg.agents["ti_manager"].allowed_tools.iter().any(|t| t == "git_rollback"));
    }

    #[test]
    fn shipped_small_model_profile_is_valid_and_lean() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/config.t480.yaml");
        let cfg = HarnessConfig::load_from_file(&p).expect("config/config.t480.yaml debe ser válida");
        assert!(!cfg.server.enable_slot_caching);
        assert_eq!(cfg.context_budget.max_context_tokens, 16384);
        // Sin modelo multimodal en el perfil ligero
        assert!(cfg.agents.values().all(|a| !a.allowed_tools.iter().any(|t| t == "vision_inspect")));
        // Thinking desactivado en todos los agentes (tokens caros en CPU)
        assert!(cfg.agents.values().all(|a| a.reasoning_budget == Some(0)));
        assert!(cfg.agents["semi_sr_dev"].system_prompt.contains("go vet"));
    }

    #[test]
    fn project_overlay_sets_verify_command() {
        let ws = std::env::temp_dir().join(format!("oai_overlay_{}", std::process::id()));
        fs::create_dir_all(ws.join(".harness")).unwrap();
        fs::write(ws.join(".harness/project.yaml"), "verify_command: \"cargo check -q\"
").unwrap();
        let mut cfg = sample_config();
        cfg.apply_project_overlay(&ws).unwrap();
        assert_eq!(cfg.verify_command.as_deref(), Some("cargo check -q"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn untrusted_workspace_configs_are_not_candidates() {
        let ws = PathBuf::from("/tmp/client_proj");
        let cwd = PathBuf::from("/tmp/other");
        let untrusted = collect_config_candidates(Some(&ws), &cwd, false);
        assert!(!untrusted.iter().any(|(p, _)| p.starts_with(&ws)));
        let trusted = collect_config_candidates(Some(&ws), &cwd, true);
        let pos_local = trusted
            .iter()
            .position(|(p, _)| p == &ws.join(".harness/config.yaml"))
            .unwrap();
        let pos_template = trusted
            .iter()
            .position(|(p, _)| p == &ws.join("config/config.yaml"))
            .unwrap();
        assert!(pos_local < pos_template);
        // Nombres genéricos de raíz (`config.yaml` de k8s, Hugo, etc.) ya no se consideran
        assert!(!trusted.iter().any(|(p, _)| p == &ws.join("config.yaml")));
    }
}
