pub mod agent_spec;
pub mod assignment;
pub mod autonomy;
pub mod checkpoint;
pub mod client;
pub mod events;
pub mod loop_guard;
pub mod text_tools;
pub mod orchestrator;
pub mod risk;
pub mod runtime;
pub mod sandbox;
pub mod source_gate;
pub mod subagent;

/// Serializa corridas agénticas sobre el mismo workspace (proxy HTTP, MCP y ACP pueden recibir
/// peticiones concurrentes; todas comparten slot KV, sesión y archivos).
pub static RUN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod e2e_tests;
