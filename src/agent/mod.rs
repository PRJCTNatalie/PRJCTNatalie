//! The agent loop: drives the model, executes tool calls, accumulates history.

pub mod subagent;

use crate::config::Config;
use crate::llm::client::OpenAiClient;
use crate::llm::types::{ChatRequest, Message};
use crate::session::{Session, SessionStore};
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
    #[error("session error: {0}")]
    Session(#[from] crate::session::SessionError),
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
    session_store: Option<SessionStore>,
    session_id: Option<String>,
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
            session_store: None,
            session_id: None,
        };
        agent
            .messages
            .push(Message::system(agent.config.system_prompt.clone()));
        agent
    }

    /// Create an agent bound to a persisted session. On construction, the
    /// session is loaded from disk if it exists; otherwise a fresh session is
    /// started. Every turn is auto-saved.
    pub fn new_with_session(
        config: Config,
        session_id: impl Into<String>,
        store: SessionStore,
    ) -> Result<Self, AgentError> {
        let session_id = session_id.into();
        let mut agent =
            Self::new_with_depth(config.clone(), 0, subagent::DEFAULT_MAX_SUBAGENT_DEPTH);
        agent.session_store = Some(store);
        agent.session_id = Some(session_id.clone());

        match agent.session_store.as_ref().unwrap().load(&session_id) {
            Ok(session) => {
                agent.messages = session.messages;
                // Ensure the system prompt is present.
                if agent.messages.is_empty() || agent.messages[0].role != "system" {
                    agent
                        .messages
                        .insert(0, Message::system(agent.config.system_prompt.clone()));
                }
            }
            Err(crate::session::SessionError::NotFound(_)) => {
                // Fresh session; system prompt already added by new_with_depth.
            }
            Err(e) => return Err(e.into()),
        }
        Ok(agent)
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

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn messages_len(&self) -> usize {
        self.messages.len()
    }

    /// Bind this agent to a session id for auto-save. If not already bound to
    /// a store, a default store is created.
    pub fn bind_session(&mut self, session_id: impl Into<String>) {
        if self.session_store.is_none() {
            self.session_store = Some(SessionStore::new());
        }
        self.session_id = Some(session_id.into());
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

    /// Persist the current conversation to the bound session (if any).
    pub fn save_session(&mut self) -> Result<(), AgentError> {
        let (Some(store), Some(id)) = (&self.session_store, &self.session_id) else {
            return Ok(());
        };
        let session = Session {
            id: id.clone(),
            messages: self.messages.clone(),
        };
        store.save(&session)?;
        Ok(())
    }

    /// Load a different session into this agent, replacing current history.
    pub fn load_session(&mut self, session_id: &str) -> Result<(), AgentError> {
        let store = self.session_store.as_ref().cloned().ok_or_else(|| {
            AgentError::Session(crate::session::SessionError::NotFound(
                session_id.to_string(),
            ))
        })?;
        let session = store.load(session_id)?;
        self.messages = session.messages;
        if self.messages.is_empty() || self.messages[0].role != "system" {
            self.messages
                .insert(0, Message::system(self.config.system_prompt.clone()));
        }
        self.session_id = Some(session_id.to_string());
        Ok(())
    }

    /// Reset conversation history, keeping the system prompt.
    pub fn reset(&mut self) {
        self.messages.clear();
        self.messages
            .push(Message::system(self.config.system_prompt.clone()));
    }

    /// Send one user turn and return the final assistant reply.
    pub async fn chat(&mut self, user_input: &str) -> Result<String, AgentError> {
        self.messages.push(Message::user(user_input));

        let mut reply: Option<String> = None;
        for _round in 0..self.max_tool_rounds {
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
            let choice = response
                .choices
                .into_iter()
                .next()
                .ok_or(AgentError::NoResponse)?;
            let msg = choice.message;

            if let Some(calls) = msg.tool_calls.clone() {
                if calls.is_empty() {
                    let content = msg.content.clone().unwrap_or_default();
                    self.messages.push(Message::assistant(content.clone()));
                    reply = Some(content);
                    break;
                }
                self.messages
                    .push(Message::assistant_tool_calls(calls.clone()));

                for call in calls {
                    let args: serde_json::Value = serde_json::from_str(&call.function.arguments)
                        .unwrap_or(serde_json::json!({}));
                    tracing::debug!(tool = %call.function.name, "executing tool");
                    let result = match self.tools.call(&call.function.name, args).await {
                        Ok(r) => r,
                        Err(e) => format!("tool error: {e}"),
                    };
                    self.messages.push(Message::tool(
                        call.id.clone(),
                        call.function.name.clone(),
                        result,
                    ));
                }
                continue;
            }

            let content = msg.content.clone().unwrap_or_default();
            self.messages.push(Message::assistant(content.clone()));
            reply = Some(content);
            break;
        }

        let reply = reply.ok_or(AgentError::TooManyToolRounds(self.max_tool_rounds))?;

        // Auto-save the session after each turn (if bound to one).
        self.save_session()?;

        Ok(reply)
    }
}
