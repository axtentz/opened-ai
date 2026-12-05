// `x % n == 0` se mantiene por compatibilidad con toolchains < 1.87 (sin `is_multiple_of`).
#![allow(clippy::manual_is_multiple_of)]

mod config;
mod core;
mod interfaces;
mod skills;
mod tools;

use crate::config::HarnessConfig;
use crate::core::client::{ChatMessage, LlamaClient};
use crate::core::orchestrator::{build_manager_system_prompt, run_orchestrator};
use crate::core::runtime::estimate_tokens;
use crate::core::sandbox::{self, PermissionMode};
use crate::core::subagent::run_disposable_subagent;
use crate::interfaces::acp_server::run_acp_stdio_server;
use crate::interfaces::chat_tui::{interactive_approver, run_interactive_chat};
use crate::interfaces::mcp_server::run_mcp_stdio_server;
use crate::interfaces::openai_proxy::run_openai_proxy_server;
use crate::interfaces::tui_hud;
use crate::skills::discover_skills;
use crate::tools::get_tools_schema;
use crate::tools::vision_cdp::tool_vision_inspect;
use crate::tools::web_rag::tool_web_rag;
use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "oai",
    version,
    about = "⚡ Opened-AI: harness agéntico ligero para LLMs locales (llama.cpp / ik_llama.cpp + llama-swap)"
)]
struct Cli {
    /// Ruta opcional a config.yaml o config.json
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Perfil con nombre: carga `config.<perfil>.yaml` de tu carpeta de config
    /// (ej. `--profile t480`). También `OPENED_AI_PROFILE`. Incompatible con `--config`.
    #[arg(long, global = true, conflicts_with = "config")]
    profile: Option<String>,

    /// Directorio del proyecto sobre el que actuar (default: directorio actual)
    #[arg(short, long, global = true)]
    workspace: Option<PathBuf>,

    /// Sobreescribe IP/URL del servidor llama-swap (ej: 192.168.18.10 o http://192.168.18.10:8080/v1)
    #[arg(short, long, global = true)]
    server: Option<String>,

    /// Modo de permisos: auto (pregunta lo peligroso) | ask | read_only | yolo
    #[arg(long, global = true)]
    permissions: Option<String>,

    /// Atajo de `--permissions yolo`: nunca pregunta (sigue bloqueando comandos destructivos)
    #[arg(long, global = true)]
    yolo: bool,

    /// Atajo de `--permissions read_only`: sin escrituras ni shell
    #[arg(long, global = true)]
    read_only: bool,

    /// Confía en este workspace (carga su config/skills/memoria locales) y lo recuerda
    #[arg(long, global = true)]
    trust_workspace: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Lista los agentes configurados y el coste en tokens de sus prompts
    Agents,
    /// Lista las Skills instaladas (skills/*/SKILL.md)
    Skills,
    /// Diagnóstico: config cargada, confianza, permisos, conexión y modelos
    Status,
    /// Ejecuta una tarea completa liderada por el TI Manager
    Run {
        /// Instrucción u objetivo para el TI Manager
        goal: String,
    },
    /// Invoca directamente un subagente con contexto desechable
    Subagent {
        agent_name: String,
        task: String,
    },
    /// Búsqueda web comprimida o extracción de Markdown de una URL
    WebRag { query_or_url: String },
    /// Captura con Chrome/Edge headless + auditoría DOM + visión multimodal
    Vision {
        target: String,
        #[arg(long, default_value = "desktop")]
        viewport: String,
        #[arg(long)]
        prompt: Option<String>,
    },
    /// Lista o restaura checkpoints Git automáticos (`oai undo [ref]`)
    Undo {
        /// Ref o hash; sin argumento restaura el más reciente. `--list` para listar.
        target: Option<String>,
        #[arg(long)]
        list: bool,
    },
    /// Imprime la config efectiva en JSON (diagnóstico)
    ConfigDump,
    /// Imprime lo que recibe un agente: system prompt, guía de OS y schemas de tools (JSON)
    AgentSpec {
        agent_name: String,
    },
    /// TUI interactiva
    Chat,
    /// Servidor MCP sobre stdio (Claude Desktop, Cursor, Antigravity, VS Code…)
    Mcp,
    /// Servidor ACP v1 sobre stdio (Zed, codecompanion.nvim, avante.nvim…)
    Acp,
    /// Proxy HTTP OpenAI-compatible (Continue, OpenWebUI, codecompanion…)
    Serve {
        /// IP de escucha (fuera de loopback exige `serve.api_token`)
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(short, long, default_value_t = 8090)]
        port: u16,
    },
}

fn is_interactive_command(c: &Commands) -> bool {
    matches!(c, Commands::Chat | Commands::Run { .. } | Commands::Subagent { .. })
}

/// Decide si se confía en el workspace (config/skills/memoria locales).
fn resolve_trust(cli: &Cli, workspace: &Path) -> bool {
    if cli.trust_workspace {
        if let Err(e) = sandbox::persist_trust(workspace) {
            eprintln!("[oai] No se pudo recordar la confianza: {}", e);
        }
        return true;
    }
    if sandbox::is_trusted(workspace) {
        return true;
    }
    if !config::workspace_has_local_overrides(workspace) {
        return false;
    }
    let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if tty && is_interactive_command(&cli.command) {
        eprint!(
            "⚠️  `{}` trae configuración/skills propias (.harness/, skills/, opened-ai.yml).\n   ¿Confías en este workspace? Podrían cambiar el endpoint o inyectar instrucciones. [s/N] ",
            workspace.display()
        );
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_ok() {
            let a = line.trim().to_lowercase();
            if a == "s" || a == "si" || a == "sí" || a == "y" || a == "yes" {
                let _ = sandbox::persist_trust(workspace);
                return true;
            }
        }
        eprintln!("   → Se ignoran config/skills/memoria del workspace (usa --trust-workspace para cambiarlo).");
        false
    } else {
        eprintln!(
            "[oai] Workspace no confiable: se ignoran su config/skills locales (usa --trust-workspace)."
        );
        false
    }
}

fn agent_prompt_tokens(config: &HarnessConfig, workspace: &Path, name: &str) -> (usize, usize) {
    let Some(a) = config.agents.get(name) else { return (0, 0) };
    let system = if name == "ti_manager" {
        build_manager_system_prompt(config, workspace)
    } else {
        a.system_prompt.clone()
    };
    let sys_tk = estimate_tokens(&[ChatMessage::system(system)]);
    let tools_json = serde_json::to_string(&get_tools_schema(&a.allowed_tools)).unwrap_or_default();
    (sys_tk, tools_json.len() * 10 / 32)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let workspace = cli
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let workspace = std::fs::canonicalize(&workspace)
        .map(|p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\")))
        .unwrap_or(workspace);

    let trusted = resolve_trust(&cli, &workspace);
    sandbox::set_workspace_trusted(trusted);

    let profile = cli.profile.clone().or_else(|| {
        std::env::var("OPENED_AI_PROFILE").ok().filter(|p| !p.trim().is_empty())
    });
    let config_path = match (&cli.config, profile.as_deref()) {
        (Some(p), _) => Some(p.clone()),
        (None, Some(name)) => Some(config::resolve_profile(name)?),
        (None, None) => None,
    };
    let mut config = HarnessConfig::load_for_workspace(config_path.as_deref(), Some(&workspace), trusted)?;
    if let Some(srv) = cli.server.as_deref() {
        config.apply_server_override(srv);
    }

    // Permisos: CLI > config
    let mode = if cli.yolo {
        PermissionMode::Yolo
    } else if cli.read_only {
        PermissionMode::ReadOnly
    } else if let Some(m) = cli.permissions.as_deref() {
        PermissionMode::parse(m).ok_or_else(|| anyhow::anyhow!("--permissions inválido: {}", m))?
    } else {
        PermissionMode::parse(&config.permissions.mode).unwrap_or(PermissionMode::Auto)
    };
    sandbox::set_mode(mode);
    sandbox::configure_rules(&config.permissions.deny_commands, &config.permissions.ask_commands);
    if config.context_budget.trace {
        core::events::enable_trace(&workspace);
    }

    // `run`/`subagent` en terminal: preguntar por stdin; en headless se deniega lo peligroso.
    if matches!(cli.command, Commands::Run { .. } | Commands::Subagent { .. }) && std::io::stdin().is_terminal() {
        tui_hud::set_interactive_clarify_enabled(true);
        sandbox::set_approver(Some(interactive_approver()));
    }

    match cli.command {
        Commands::Agents => {
            let mut names: Vec<&String> = config.agents.keys().collect();
            names.sort_by_key(|n| (*n != "ti_manager", (*n).clone()));
            for name in names {
                let a = &config.agents[name];
                let (sys_tk, tools_tk) = agent_prompt_tokens(&config, &workspace, name);
                println!("• {:<20} {} · {}", name, a.role, a.model);
                println!(
                    "  ├─ Prompt base ≈ {} tk (system {} + tools {}) · max_tokens {} · pasos {}",
                    sys_tk + tools_tk,
                    sys_tk,
                    tools_tk,
                    a.max_tokens,
                    if a.max_iterations == 0 { "∞".to_string() } else { a.max_iterations.to_string() }
                );
                if let Some(v) = a.verify_command.as_ref().or(config.verify_command.as_ref()) {
                    if a.allowed_tools.iter().any(|t| t == "apply_diff" || t == "write_file") && !v.is_empty() {
                        println!("  ├─ Verificación: `{}`", v);
                    }
                }
                println!("  └─ Tools: {}\n", a.allowed_tools.join(", "));
            }
        }
        Commands::Skills => {
            for s in discover_skills(&workspace) {
                println!("• {:<24} | {}", s.name, s.description);
                if !s.triggers.is_empty() {
                    println!("  ├─ Triggers: {}", s.triggers.join(", "));
                }
                println!("  └─ {}\n", s.file_path.display());
            }
        }
        Commands::Status => {
            println!(
                "Config:      {}",
                config.loaded_from.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
            );
            println!("Workspace:   {} ({})", workspace.display(), if trusted { "confiable" } else { "no confiable" });
            println!("Permisos:    {}", mode.label());
            let (sys_tk, tools_tk) = agent_prompt_tokens(&config, &workspace, "ti_manager");
            println!(
                "TI Manager:  prompt base ≈ {} tk de {} ({:.1}%)",
                sys_tk + tools_tk,
                config.context_budget.max_context_tokens,
                (sys_tk + tools_tk) as f64 * 100.0 / config.context_budget.max_context_tokens.max(1) as f64
            );
            println!("Servidor:    {}", config.server.base_url);
            let client = LlamaClient::new(config.server.clone())?;
            match client.list_models().await {
                Ok(models) => {
                    println!("[OK] {} modelos disponibles", models.len());
                    let mut missing: Vec<String> = config
                        .agents
                        .values()
                        .map(|a| a.model.clone())
                        .filter(|m| !models.contains(m))
                        .collect();
                    missing.sort();
                    missing.dedup();
                    for m in &models {
                        println!("  - {}", m);
                    }
                    if !missing.is_empty() {
                        println!("[WARN] Modelos de la config que el servidor no expone: {:?}", missing);
                    }
                }
                Err(e) => println!("[WARN] Servidor no disponible en {}: {}", config.server.base_url, e),
            }
        }
        Commands::Run { goal } => {
            let client = LlamaClient::new(config.server.clone())?;
            let summary = run_orchestrator(&client, &config, &workspace, &goal).await?;
            println!("\n{}", summary.final_response);
        }
        Commands::Subagent { agent_name, task } => {
            let client = LlamaClient::new(config.server.clone())?;
            let report = run_disposable_subagent(&client, &config, &workspace, &agent_name, &task, None).await?;
            println!("\n{}", report.to_compact_prompt_block());
            if !report.is_progress() {
                std::process::exit(2);
            }
        }
        Commands::WebRag { query_or_url } => {
            let args = if query_or_url.starts_with("http://") || query_or_url.starts_with("https://") {
                json!({ "url": query_or_url, "max_chars": 4000 })
            } else {
                json!({ "query": query_or_url, "max_chars": 4000 })
            };
            println!("{}", tool_web_rag(&args, &config.permissions.allowed_private_hosts).await);
        }
        Commands::Vision { target, viewport, prompt } => {
            let mut args = json!({ "target": target, "viewport": viewport });
            if let Some(p) = prompt {
                args["prompt"] = json!(p);
            }
            println!("{}", tool_vision_inspect(&args, &workspace, &config.server, None).await);
        }
        Commands::Undo { target, list } => {
            if list {
                for (r, h, l) in core::checkpoint::list_checkpoints(&workspace).await {
                    println!("{}  {}  {}", h, l, r);
                }
            } else {
                println!("{}", core::checkpoint::rollback(&workspace, target.as_deref()).await);
            }
        }
        Commands::ConfigDump => println!("{}", serde_json::to_string_pretty(&config)?),
        Commands::AgentSpec { agent_name } => {
            let a = config
                .agents
                .get(&agent_name)
                .ok_or_else(|| anyhow::anyhow!("Agente `{}` no existe", agent_name))?;
            let system = if agent_name == "ti_manager" {
                build_manager_system_prompt(&config, &workspace)
            } else {
                a.system_prompt.clone()
            };
            let spec = json!({
                "agent": agent_name,
                "model": a.model,
                "temperature": a.temperature,
                "max_tokens": a.max_tokens,
                "extra_body": a.effective_extra_body(),
                "system_prompt": system,
                "os_hint": crate::tools::runtime_os_shell_hint(),
                "tools": get_tools_schema(&a.allowed_tools),
            });
            println!("{}", serde_json::to_string_pretty(&spec)?);
        }
        Commands::Chat => run_interactive_chat(&config, &workspace).await?,
        Commands::Mcp => run_mcp_stdio_server(&config, &workspace).await?,
        Commands::Acp => run_acp_stdio_server(&config, &workspace).await?,
        Commands::Serve { host, port } => run_openai_proxy_server(&config, &workspace, &host, port).await?,
    }

    Ok(())
}
