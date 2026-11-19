//! Runtime compartido por todos los bucles agénticos (TI Manager, subagentes y modo directo):
//! - presupuesto de contexto **antes** de cada llamada (compacta en vez de dejar que el servidor falle),
//! - recuperación ante `ContextOverflow`,
//! - despacho de herramientas con validación de argumentos, loop guard, HUD y eventos.

use crate::config::HarnessConfig;
use crate::core::client::{parse_valid_tool_args, ChatMessage, ChatRequest, ContextOverflow, LlamaClient, LlmResponse, ToolCall};
use crate::core::events::{self, AgentEvent};
use crate::core::loop_guard::LoopGuard;
use crate::core::subagent::compact_ephemeral_history;
use crate::interfaces::tui_hud;
use crate::tools::{execute_tool, ToolCtx, ToolOutput};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::time::Instant;

/// Estimación barata de tokens (~3.2 chars/token para código y español mezclados + overhead por mensaje).
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    let chars: usize = messages
        .iter()
        .map(|m| {
            m.content.as_ref().map(|c| c.len()).unwrap_or(0)
                + m.tool_calls
                    .as_ref()
                    .map(|tcs| tcs.iter().map(|t| t.function.arguments.len() + t.function.name.len() + 16).sum())
                    .unwrap_or(0)
        })
        .sum();
    chars * 10 / 32 + messages.len() * 8
}

/// Recorta salidas de herramientas antiguas (conserva las `keep_last` más recientes intactas).
pub fn shrink_tool_outputs(messages: &mut [ChatMessage], keep_last: usize, max_chars: usize) -> bool {
    let tool_idx: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "tool")
        .map(|(i, _)| i)
        .collect();
    let mut changed = false;
    let cut = tool_idx.len().saturating_sub(keep_last);
    for &i in &tool_idx[..cut] {
        if let Some(c) = messages[i].content.as_mut() {
            if c.chars().count() > max_chars {
                let head: String = c.chars().take(max_chars).collect();
                *c = format!("{}… [salida antigua recortada]", head);
                changed = true;
            }
        }
    }
    changed
}

pub struct AgentRunner<'a> {
    pub client: &'a LlamaClient,
    pub config: &'a HarnessConfig,
    pub workspace: &'a Path,
    pub agent: String,
    pub depth: usize,
    pub allowed: Vec<String>,
    pub loop_guard: LoopGuard,
}

pub struct LlmParams<'a> {
    pub model: &'a str,
    pub tools: Option<Vec<Value>>,
    pub temperature: f32,
    pub max_tokens: usize,
    pub extra_body: Option<Value>,
}

impl<'a> AgentRunner<'a> {
    pub fn new(
        client: &'a LlamaClient,
        config: &'a HarnessConfig,
        workspace: &'a Path,
        agent: &str,
        allowed: Vec<String>,
        depth: usize,
    ) -> Self {
        Self {
            client,
            config,
            workspace,
            agent: agent.to_string(),
            depth,
            allowed,
            loop_guard: LoopGuard::new(2),
        }
    }

    /// Límite efectivo de prompt: min(config, n_ctx real) − respuesta − margen.
    async fn prompt_budget(&self, model: &str, max_tokens: usize) -> usize {
        let cfg_max = self.config.context_budget.max_context_tokens;
        let real = self.client.cached_context_size(model).await.unwrap_or(cfg_max);
        cfg_max.min(real).saturating_sub(max_tokens + 512).max(2048)
    }

    fn fit_to_budget(messages: &mut Vec<ChatMessage>, budget: usize) -> bool {
        let mut changed = false;
        if estimate_tokens(messages) > budget {
            changed |= shrink_tool_outputs(messages, 2, 1200);
        }
        if estimate_tokens(messages) > budget && messages.len() >= 6 {
            compact_ephemeral_history(messages);
            changed = true;
        }
        if estimate_tokens(messages) > budget {
            changed |= shrink_tool_outputs(messages, 0, 400);
        }
        changed
    }

    /// Llama al LLM con control de presupuesto y un reintento tras compactar si el servidor
    /// reporta desborde de contexto.
    pub async fn call_llm(&self, messages: &mut Vec<ChatMessage>, p: &LlmParams<'_>) -> Result<LlmResponse> {
        let budget = self.prompt_budget(p.model, p.max_tokens).await;
        if Self::fit_to_budget(messages, budget) {
            tui_hud::push_notice(
                self.depth,
                false,
                &format!("· Contexto de @{} ajustado al presupuesto (~{} tk)", self.agent, budget),
            );
        }
        let strip = self.config.context_budget.strip_historical_thinking;
        let mut attempt = 0;
        loop {
            let res = self
                .client
                .chat(ChatRequest {
                    model: p.model,
                    messages,
                    tools: p.tools.clone(),
                    temperature: p.temperature,
                    max_tokens: p.max_tokens,
                    strip_thinking: strip,
                    extra_body: p.extra_body.clone(),
                })
                .await;
            match res {
                Ok(r) => {
                    events::emit(AgentEvent::LlmCall {
                        agent: self.agent.clone(),
                        model: p.model.to_string(),
                        prompt_tokens: r.prompt_tokens,
                        completion_tokens: r.completion_tokens,
                        tps: r.tokens_per_sec,
                        ms: r.elapsed_ms,
                        finish_reason: r.finish_reason.clone(),
                    });
                    if !r.reasoning.trim().is_empty() {
                        events::emit(AgentEvent::Thinking {
                            agent: self.agent.clone(),
                            text: r.reasoning.clone(),
                        });
                    }
                    return Ok(r);
                }
                Err(e) if attempt == 0 && e.downcast_ref::<ContextOverflow>().is_some() => {
                    attempt += 1;
                    tui_hud::push_notice(self.depth, true, "⚠️ Contexto excedido en el servidor; compactando y reintentando.");
                    Self::fit_to_budget(messages, budget / 2);
                    if messages.len() >= 6 {
                        compact_ephemeral_history(messages);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Ejecuta una tool call validando argumentos y bucles; emite HUD + eventos.
    pub async fn run_tool(&mut self, tc: &ToolCall, step_label: &str) -> ToolOutput {
        let name = tc.function.name.as_str();
        if let Err(err_msg) = parse_valid_tool_args(&tc.function.arguments) {
            tui_hud::push_notice(
                self.depth,
                true,
                &format!("⚠️ Tool `{}` truncada/inválida en @{}; pidiendo reintento.", name, self.agent),
            );
            return ToolOutput { text: err_msg, ok: false, mutated: false };
        }
        if let Err(msg) = self.loop_guard.check_call(name, &tc.function.arguments) {
            tui_hud::push_notice(self.depth, true, &format!("⚠️ {}", msg));
            return ToolOutput { text: msg, ok: false, mutated: false };
        }

        let (verb, target) = tui_hud::format_tool_target(name, &tc.function.arguments);
        tui_hud::push_action(self.depth, verb, &target, step_label);
        let path = serde_json::from_str::<Value>(&tc.function.arguments)
            .ok()
            .and_then(|v| v["path"].as_str().map(|s| s.to_string()));
        events::emit(AgentEvent::ToolStart {
            id: tc.id.clone(),
            agent: self.agent.clone(),
            tool: name.to_string(),
            title: format!("{} {}", verb, target),
            kind: events::tool_kind(name),
            path,
        });

        let t0 = Instant::now();
        let ctx = ToolCtx {
            workspace: self.workspace,
            config: self.config,
            agent: &self.agent,
            allowed: &self.allowed,
        };
        let out = execute_tool(&ctx, name, &tc.function.arguments).await;
        if out.mutated {
            self.loop_guard.note_mutation();
        }
        events::emit(AgentEvent::ToolEnd {
            id: tc.id.clone(),
            agent: self.agent.clone(),
            tool: name.to_string(),
            ok: out.ok,
            ms: t0.elapsed().as_millis(),
            preview: out.text.chars().take(600).collect(),
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrink_keeps_recent_outputs() {
        let mut msgs = vec![
            ChatMessage::system("s"),
            ChatMessage::tool_result("a", "read_file", "x".repeat(5000)),
            ChatMessage::tool_result("b", "read_file", "y".repeat(5000)),
        ];
        let before = estimate_tokens(&msgs);
        assert!(shrink_tool_outputs(&mut msgs, 1, 100));
        assert!(msgs[1].content.as_ref().unwrap().len() < 200);
        assert_eq!(msgs[2].content.as_ref().unwrap().len(), 5000);
        assert!(estimate_tokens(&msgs) < before);
    }
}
