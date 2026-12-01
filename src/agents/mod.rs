//! Agent abstraction layer for multi-agent support.
//!
//! This module provides a unified interface for different coding agents
//! (Claude Code, Aider, Cursor, etc.) using the Adapter and Facade patterns.
//!
//! # Architecture
//!
//! - [`Agent`] trait: Defines the interface all agent adapters must implement
//! - [`ToolNameMapping`]: Handles conversion between agent-specific and canonical tool names
//! - [`AgentHarness`]: Facade providing unified access to all agents
//!
//! # Example
//!
//! ```ignore
//! use aptitude::{AgentHarness, AgentType, ExecutionConfig};
//!
//! let harness = AgentHarness::new();
//! let config = ExecutionConfig::new();
//! let output = harness.execute(Some(AgentType::Claude), "Hello", config)?;
//!
//! for call in &output.result.tool_calls {
//!     println!("Tool: {}", call.name);
//! }
//! ```

mod claude;
mod harness;
#[cfg(feature = "kiro")]
mod kiro;

use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use async_trait::async_trait;

use crate::parser::ToolCall;

pub use harness::{AgentHarness, AgentType, ExecutionOutput, NormalizedResult};

// Re-export Claude session helpers for streaming module
pub(crate) use claude::{build_claude_command, SessionLocator, SESSION_FILE_GRACE};
pub use claude::claude_version;

// =========================================================================
// Agent trait and execution types
// =========================================================================

/// Configuration for agent execution.
#[derive(Debug, Clone, Default)]
pub struct ExecutionConfig {
    /// Working directory for agent execution.
    pub working_dir: Option<PathBuf>,
    /// Extra arguments to pass to the agent CLI.
    pub extra_args: Vec<String>,
    /// Agent run options (permissions, tool lists, model).
    ///
    /// Each adapter maps these onto its own CLI flags; `options.extra_args`
    /// are appended after `extra_args`.
    pub options: AgentOptions,
    /// Environment variables set on the agent process (in addition to the inherited ones).
    pub env: Vec<(String, String)>,
}

/// Prompt-cache TTL for agent runs: `run.cache_ttl` in `.aptitude.yaml`.
///
/// Claude Code 2.1.333 writes its prompt cache with the 1-hour TTL by default (FACTS.md
/// section 7), which costs 2× input per written token against 1.25× for 5 minutes. Test and
/// trigger runs repeat within minutes, so the default here is `5m`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum CacheTtl {
    /// `CLAUDE_CODE_PROMPT_CACHE_TTL=5m` and `CLAUDE_CODE_MESSAGES_PROMPT_CACHE_TTL=5m`.
    #[default]
    #[serde(rename = "5m")]
    FiveMinutes,
    /// Both set to `1h`.
    #[serde(rename = "1h")]
    OneHour,
    /// Set nothing: Claude Code's own default.
    #[serde(rename = "default")]
    AgentDefault,
}

/// The Claude Code env vars that set the prompt-cache TTL (names checked against the
/// 2.1.333 binary).
pub const CACHE_TTL_VARS: [&str; 2] = ["CLAUDE_CODE_PROMPT_CACHE_TTL", "CLAUDE_CODE_MESSAGES_PROMPT_CACHE_TTL"];

impl CacheTtl {
    /// The env vars to set. A variable already set in aptitude's own environment is left
    /// alone, so an exported value wins.
    pub fn env(self) -> Vec<(String, String)> {
        let value = match self {
            CacheTtl::FiveMinutes => "5m",
            CacheTtl::OneHour => "1h",
            CacheTtl::AgentDefault => return Vec::new(),
        };
        CACHE_TTL_VARS
            .iter()
            .filter(|k| std::env::var_os(k).is_none())
            .map(|k| (k.to_string(), value.to_string()))
            .collect()
    }

    /// `run.cache_ttl` from the `.aptitude.yaml` found from `start` upward; the default when
    /// there is no file or no key. A bad value is an error.
    #[cfg(feature = "yaml")]
    pub fn discover(start: &std::path::Path) -> Result<CacheTtl> {
        #[derive(serde::Deserialize, Default)]
        struct File {
            #[serde(default)]
            run: Option<Run>,
        }
        #[derive(serde::Deserialize, Default)]
        struct Run {
            #[serde(default)]
            cache_ttl: Option<CacheTtl>,
        }
        let Some(path) = crate::config::find_config_file(start) else { return Ok(CacheTtl::default()) };
        let text = std::fs::read_to_string(&path)?;
        if text.trim().is_empty() {
            return Ok(CacheTtl::default());
        }
        let f: File = serde_yaml::from_str(&text)
            .map_err(|e| anyhow::anyhow!("{}: run.cache_ttl must be 5m, 1h or default: {e}", path.display()))?;
        Ok(f.run.and_then(|r| r.cache_ttl).unwrap_or_default())
    }
}

/// Agent run options resolved from CLI, test file, and config.
///
/// Each adapter maps these onto its own CLI flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct AgentOptions {
    /// Permission mode (e.g. Claude's `--permission-mode`).
    pub permission_mode: Option<String>,
    /// Tools the agent may use without prompting.
    pub allowed_tools: Vec<String>,
    /// Tools the agent may not use.
    pub disallowed_tools: Vec<String>,
    /// Model override.
    pub model: Option<String>,
    /// Extra raw arguments for the agent CLI.
    pub extra_args: Vec<String>,
    /// Keep the user's own MCP servers (claude.ai connectors, user-scope servers) out of
    /// the run. The Claude adapter passes `--strict-mcp-config`, plus `--mcp-config
    /// <workdir>/.mcp.json` when the workdir has one. Other agents ignore it. Off by
    /// default here; test runs (`run`, `prune`, `trigger`) turn it on unless `mcp: allow`.
    pub isolate_mcp: bool,
}

impl ExecutionConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_working_dir(mut self, dir: PathBuf) -> Self {
        self.working_dir = Some(dir);
        self
    }

    /// Set all agent run options at once.
    pub fn with_options(mut self, options: AgentOptions) -> Self {
        self.options = options;
        self
    }

    /// Add environment variables for the agent process.
    pub fn with_env(mut self, env: impl IntoIterator<Item = (String, String)>) -> Self {
        self.env.extend(env);
        self
    }

    /// Set the permission mode.
    pub fn with_permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.options.permission_mode = Some(mode.into());
        self
    }

    /// Set the tools the agent may use without prompting.
    pub fn with_allowed_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.allowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// Set the tools the agent may not use.
    pub fn with_disallowed_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.disallowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// Set the model override.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.options.model = Some(model.into());
        self
    }

    /// Append raw arguments for the agent CLI.
    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.options.extra_args.extend(args.into_iter().map(Into::into));
        self
    }

    /// All raw extra arguments: `extra_args` followed by `options.extra_args`.
    pub fn all_extra_args(&self) -> Vec<String> {
        self.extra_args
            .iter()
            .chain(self.options.extra_args.iter())
            .cloned()
            .collect()
    }
}

/// Raw result from agent execution before normalization.
pub struct RawExecutionResult {
    /// Path to the session log file, if the agent produces one.
    pub session_log_path: Option<PathBuf>,
    /// Stdout from the agent command.
    pub stdout: Option<String>,
    /// Opaque agent-specific context passed from `execute()` to `parse_session()`.
    ///
    /// Each agent can store its own session-recovery data here (e.g., database
    /// query parameters) without polluting the shared struct with agent-specific fields.
    pub agent_context: Option<Box<dyn Any + Send>>,
    /// The agent process's exit code, when it ran and exited normally.
    pub exit_code: Option<i32>,
}

impl std::fmt::Debug for RawExecutionResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawExecutionResult")
            .field("session_log_path", &self.session_log_path)
            .field("stdout", &self.stdout)
            .field("agent_context", &self.agent_context.as_ref().map(|_| "..."))
            .field("exit_code", &self.exit_code)
            .finish()
    }
}

/// The core trait that all agent adapters must implement.
///
/// Each agent (Claude Code, Aider, Cursor, etc.) implements this trait
/// to provide a unified interface for execution and parsing.
#[async_trait]
pub trait Agent: Send + Sync {
    /// Unique identifier for this agent (e.g., "claude", "aider", "cursor").
    fn name(&self) -> &'static str;

    /// Execute the agent with a prompt.
    ///
    /// Returns a raw execution result that can be parsed for tool calls.
    fn execute(&self, prompt: &str, config: &ExecutionConfig) -> Result<RawExecutionResult>;

    /// Parse the agent's output/log format and extract tool calls.
    ///
    /// Returns tool calls in the agent's native naming convention.
    fn parse_session(&self, result: &RawExecutionResult) -> Result<Vec<ToolCall>>;

    /// Return the tool name mapping for this agent.
    ///
    /// Maps agent-specific tool names to canonical names.
    fn tool_mapping(&self) -> &ToolNameMapping;

    /// Whether this agent supports streaming execution via session file tailing.
    ///
    /// Agents that return `true` can be used with `execute_streaming()`.
    /// Default is `false` — agents opt in to streaming support.
    fn supports_streaming(&self) -> bool {
        false
    }

    /// Whether parsed tool calls carry an [`outcome`](crate::ToolOutcome)
    /// (success / error / denied).
    ///
    /// When `false`, assertions with an `outcome:` filter other than `any`
    /// fail with "outcome filters are not supported by the <agent> agent"
    /// instead of silently matching nothing. Default `false`: agents opt in.
    fn reports_outcomes(&self) -> bool {
        false
    }

    /// Check if this agent is available on the system.
    fn is_available(&self) -> bool;

    /// Run a prompt and return only the text response (no session log tracking).
    ///
    /// Used for grading/review where we only need the LLM's text output.
    /// Accepts an optional model override passed as `--model` to the CLI.
    fn grade(&self, prompt: &str, model: Option<&str>) -> Result<String>;

    /// Async version of grade for parallel processing.
    ///
    /// Default implementation wraps the synchronous grade method in spawn_blocking.
    /// Agents can override this for better async performance (e.g., native async subprocess calls).
    async fn grade_async(&self, prompt: &str, model: Option<&str>) -> Result<String> {
        // Clone data for the blocking task since we can't move self
        let prompt = prompt.to_string();
        let model = model.map(|s| s.to_string());

        // For the default implementation, we need a way to call the sync grade method
        // This is a limitation - agents should override this method for better performance
        let sync_grade_result = self.grade(&prompt, model.as_deref());
        sync_grade_result
    }
}

// =========================================================================
// Tool name mapping
// =========================================================================

/// Mapping from agent-specific to canonical tool names.
#[derive(Debug, Clone, Default)]
pub struct ToolNameMapping {
    /// Agent tool name -> Canonical name
    to_canonical: HashMap<String, String>,
}

impl ToolNameMapping {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a mapping: agent_name -> canonical_name
    pub fn add(&mut self, agent_name: &str, canonical_name: &str) -> &mut Self {
        self.to_canonical
            .insert(agent_name.to_string(), canonical_name.to_string());
        self
    }

    /// Convert agent-specific tool name to canonical.
    ///
    /// If no mapping exists, returns the original name unchanged.
    pub fn to_canonical(&self, agent_name: &str) -> String {
        self.to_canonical
            .get(agent_name)
            .cloned()
            .unwrap_or_else(|| agent_name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_mapping() {
        let mut mapping = ToolNameMapping::new();
        mapping.add("read_file", "Read");
        mapping.add("execute", "Bash");

        assert_eq!(mapping.to_canonical("read_file"), "Read");
        assert_eq!(mapping.to_canonical("execute"), "Bash");
        // Unmapped names pass through unchanged
        assert_eq!(mapping.to_canonical("Unknown"), "Unknown");
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn cache_ttl_config() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(CacheTtl::discover(d.path()).unwrap(), CacheTtl::FiveMinutes);
        let cfg = d.path().join(".aptitude.yaml");
        std::fs::write(&cfg, "ledger: true\n").unwrap();
        assert_eq!(CacheTtl::discover(d.path()).unwrap(), CacheTtl::FiveMinutes);
        std::fs::write(&cfg, "run: { cache_ttl: 1h, max_runs: 5 }\n").unwrap();
        assert_eq!(CacheTtl::discover(d.path()).unwrap(), CacheTtl::OneHour);
        std::fs::write(&cfg, "run: { cache_ttl: default }\n").unwrap();
        assert_eq!(CacheTtl::discover(d.path()).unwrap(), CacheTtl::AgentDefault);
        assert!(CacheTtl::AgentDefault.env().is_empty());
        std::fs::write(&cfg, "run: { cache_ttl: 10m }\n").unwrap();
        assert!(CacheTtl::discover(d.path()).unwrap_err().to_string().contains("5m, 1h or default"));
        // Only names the binary knows; values only when not already exported.
        for (k, v) in CacheTtl::FiveMinutes.env() {
            assert!(CACHE_TTL_VARS.contains(&k.as_str()) && v == "5m");
        }
    }
}
