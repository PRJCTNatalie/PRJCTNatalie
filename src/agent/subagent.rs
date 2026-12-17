//! Sub-agent orchestration.
//!
//! A parent `Agent` can spawn child agents, each with an independent config
//! (bring-your-own backend) or a deployed local model. Sub-agents are plain
//! `Agent` instances run as tokio tasks so they can execute concurrently.

use crate::agent::{Agent, AgentError};
use crate::config::Config;
use crate::tools::registry::{Tool, ToolError};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

static SUBAGENT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Depth of sub-agent nesting. Parent depth 0, child 1, etc.
pub const DEFAULT_MAX_SUBAGENT_DEPTH: usize = 2;

/// Opaque handle for a spawned sub-agent.
#[derive(Debug, Clone)]
pub struct SubAgentHandle {
    pub id: u64,
    pub depth: usize,
    pub config: Config,
}

impl SubAgentHandle {
    pub fn new(depth: usize, config: Config) -> Self {
        Self {
            id: SUBAGENT_COUNTER.fetch_add(1, Ordering::Relaxed),
            depth,
            config,
        }
    }
}

/// Spawn a sub-agent to handle `task`.
///
/// Checks depth, builds the child config (override wins over parent), and
/// runs the child agent to completion via `chat`.
pub async fn spawn_subagent(
    parent_depth: usize,
    parent_config: &Config,
    max_depth: usize,
    task: &str,
    override_config: Option<Config>,
) -> Result<String, AgentError> {
    if parent_depth >= max_depth {
        return Err(AgentError::SubAgentDepthExceeded {
            depth: parent_depth,
            max: max_depth,
        });
    }

    let child_config = override_config.unwrap_or_else(|| parent_config.clone());

    if !child_config.has_credentials() && child_config.base_url == parent_config.base_url {
        // No credentials and no override — suggest bring-your-own or deploy-local-ai.
        // We do not auto-download here; the caller can invoke deploy explicitly.
        tracing::warn!("sub-agent has no credentials and no override; will likely fail");
    }

    let handle = SubAgentHandle::new(parent_depth + 1, child_config.clone());
    tracing::info!(id = handle.id, depth = handle.depth, "spawning sub-agent");

    // Child agent is independent: own history, own tools (including spawn_subagent
    // but with increased depth so recursion is bounded).
    let mut child = Agent::new_with_depth(child_config, handle.depth, max_depth);
    let reply = child.chat(task).await?;
    Ok(reply)
}

/// Built-in tool that lets the LLM delegate a task to a sub-agent.
pub struct SpawnSubAgentTool {
    /// Config of the parent, captured at tool construction time.
    parent_config: Config,
    parent_depth: usize,
    max_depth: usize,
}

impl SpawnSubAgentTool {
    pub fn new(parent_config: Config, parent_depth: usize, max_depth: usize) -> Self {
        Self {
            parent_config,
            parent_depth,
            max_depth,
        }
    }
}

#[async_trait]
impl Tool for SpawnSubAgentTool {
    fn name(&self) -> &str {
        "spawn_subagent"
    }

    fn description(&self) -> &str {
        "Spawn a sub-agent to handle a delegated task. The sub-agent has its own \
         conversation history and can use tools. Use this to parallelize or delegate \
         work. Returns the sub-agent's final reply."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "Task/prompt for the sub-agent to execute."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override for the sub-agent (e.g. gpt-4o-mini)."
                },
                "base_url": {
                    "type": "string",
                    "description": "Optional OpenAI-compatible base URL for the sub-agent."
                },
                "api_key": {
                    "type": "string",
                    "description": "Optional API key for the sub-agent's backend."
                }
            },
            "required": ["task"]
        })
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let task = args
            .get("task")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("missing 'task'".into()))?;

        let override_config = if args.get("model").is_some()
            || args.get("base_url").is_some()
            || args.get("api_key").is_some()
        {
            let mut cfg = self.parent_config.clone();
            if let Some(m) = args.get("model").and_then(|v| v.as_str()) {
                cfg.model = m.to_string();
            }
            if let Some(u) = args.get("base_url").and_then(|v| v.as_str()) {
                cfg.base_url = u.to_string();
            }
            if let Some(k) = args.get("api_key").and_then(|v| v.as_str()) {
                cfg.api_key = k.to_string();
            }
            Some(cfg)
        } else {
            None
        };

        match spawn_subagent(
            self.parent_depth,
            &self.parent_config,
            self.max_depth,
            task,
            override_config,
        )
        .await
        {
            Ok(reply) => Ok(reply),
            Err(e) => Err(ToolError::Execution(e.to_string())),
        }
    }
}

/// Tool that lists the current sub-agent capability (for introspection).
pub struct SubAgentInfoTool {
    depth: usize,
    max_depth: usize,
}

impl SubAgentInfoTool {
    pub fn new(depth: usize, max_depth: usize) -> Self {
        Self { depth, max_depth }
    }
}

#[async_trait]
impl Tool for SubAgentInfoTool {
    fn name(&self) -> &str {
        "subagent_info"
    }

    fn description(&self) -> &str {
        "Return the current sub-agent depth and limits."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn call(&self, _args: Value) -> Result<String, ToolError> {
        Ok(format!(
            "depth {}/{} (remaining {})",
            self.depth,
            self.max_depth,
            self.max_depth.saturating_sub(self.depth)
        ))
    }
}
