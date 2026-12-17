//! The agent loop: drives the model, executes tool calls, accumulates history.

pub mod subagent;

use crate::config::Config;
use crate::llm::client::OpenAiClient;
use crate::llm::types::{ChatRequest, Message};
use crate::tools::builtin;
use crate::tools::registry::ToolRegistry;
use std::sync::Arc;
use thiserror::Error;

/// Errors from the agent loop.
#[derive(Debug, Error)]
pub enum AgentError {
    #[error("llm error: {0}")]
    Llm(#[from] crate::llm::client::LlmError),
    #[error("no response from model")]
    NoResponse,
    #[error("exceeded maximum tool rounds ({0})")]
    TooManyToolRounds(usize),
    #[error("sub-agent depth exceeded: depth {depth} >= max {max}")]
    SubAgentDepthExceeded { depth: usize, max: usize },
}

/// The Natalie agent.
pub struct Agent {
    config: Config,
    client: OpenAiClient,
    tools: ToolRegistry,
    messages: Vec<Message>,
    max_tool_rounds: usize,
    depth: usize,
    max_subagent_depth: usize,
}

impl Agent {
    pub fn new(config: Config) -> Self {
        Self::new_with_depth(config, 0, subagent::DEFAULT_MAX_SUBAGENT_DEPTH)
    }

    pub fn new_with_depth(config: Config, depth: usize, max_subagent_depth: usize) -> Self {
        let mut tools = ToolRegistry::new();
        builtin::register_all(&mut tools);
        // Sub-agent orchestration tools (bounded by depth).
        tools.register(Arc::new(subagent::SpawnSubAgentTool::new(
            config.clone(),
            depth,
            max_subagent_depth,
        )));
        tools.register(Arc::new(subagent::SubAgentInfoTool::new(
            depth,
            max_subagent_depth,
        )));
        let client = OpenAiClient::new(config.base_url.clone(), config.api_key.clone());
        let mut agent = Self {
            config: config.clone(),
            client,
            tools,
            messages: Vec::new(),
            max_tool_rounds: 10,
            depth,
            max_subagent_depth,
        };
        agent.messages.push(Message::system(agent.config.system_prompt.clone()));
        agent
    }

    /// Access the underlying tool registry (e.g. to add custom tools).
    pub fn tools(&mut self) -> &mut ToolRegistry {
        &mut self.tools
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    pub fn max_subagent_depth(&self) -> usize {
        self.max_subagent_depth
    }

    /// Spawn a child agent to handle `task`, optionally with an overridden config.
    /// The child's depth is `self.depth + 1`; fails if max depth is exceeded.
    pub async fn spawn_subagent(
        &self,
        task: &str,
        override_config: Option<Config>,
    ) -> Result<String, AgentError> {
        subagent::spawn_subagent(
            self.depth,
            &self.config,
            self.max_subagent_depth,
            task,
            override_config,
        )
        .await
    }

    /// Reset conversation history, keeping the system prompt.
    pub fn reset(&mut self) {
        self.messages.clear();
        self.messages.push(Message::system(self.config.system_prompt.clone()));
    }

    /// Send one user turn and return the final assistant reply.
    pub async fn chat(&mut self, user_input: &str) -> Result<String, AgentError> {
        self.messages.push(Message::user(user_input));

        for round in 0..self.max_tool_rounds {
            let request = ChatRequest {
                model: self.config.model.clone(),
                messages: self.messages.clone(),
                tools: Some(self.tools.definitions()),
                tool_choice: Some("auto".into()),
                temperature: self.config.temperature,
                max_tokens: self.config.max_tokens,
                stream: false,
            };

            let response = self.client.chat(request).await?;
            let choice = response.choices.into_iter().next().ok_or(AgentError::NoResponse)?;
            let msg = choice.message;

            if let Some(calls) = msg.tool_calls.clone() {
                if calls.is_empty() {
                    let content = msg.content.clone().unwrap_or_default();
                    self.messages.push(Message::assistant(content.clone()));
                    return Ok(content);
                }
                self.messages.push(Message::assistant_tool_calls(calls.clone()));

                for call in calls {
                    let args: serde_json::Value =
                        serde_json::from_str(&call.function.arguments).unwrap_or(serde_json::json!({}));
                    tracing::debug!(tool = %call.function.name, "executing tool");
                    let result = match self.tools.call(&call.function.name, args).await {
                        Ok(r) => r,
                        Err(e) => format!("tool error: {e}"),
                    };
                    self.messages
                        .push(Message::tool(call.id.clone(), call.function.name.clone(), result));
                }
                let _ = round;
                continue;
            }

            let content = msg.content.clone().unwrap_or_default();
            self.messages.push(Message::assistant(content.clone()));
            return Ok(content);
        }

        Err(AgentError::TooManyToolRounds(self.max_tool_rounds))
    }
}
