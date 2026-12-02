//! Agent harness facade for unified agent operations.
//!
//! This module provides the main entry point for executing agents
//! and normalizing their results.

use anyhow::{bail, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::parser::ToolCall;
use crate::trace::Trace;
use crate::streaming::{self, StreamHandle};
use super::claude::ClaudeAdapter;
#[cfg(feature = "kiro")]
use super::kiro::KiroAdapter;
use super::{Agent, ExecutionConfig, RawExecutionResult, ToolNameMapping};

/// Supported agent types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AgentType {
    #[default]
    Claude,
    #[cfg(feature = "kiro")]
    Kiro,
}

/// Parse an `--agent` value: `None` stays `None`; an unknown name is an error.
pub fn parse_agent_type(agent: Option<&str>) -> Result<Option<AgentType>> {
    match agent {
        None => Ok(None),
        Some(name) => AgentType::from_str(name)
            .ok_or_else(|| anyhow::anyhow!("Unknown agent: '{}'. Use 'aptitude agents' to list available agents.", name))
            .map(Some),
    }
}

impl AgentType {
    /// Parse an agent type from a string.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "claude" | "claude-code" => Some(AgentType::Claude),
            #[cfg(feature = "kiro")]
            "kiro" => Some(AgentType::Kiro),
            _ => None,
        }
    }

    /// Get the string name for this agent type.
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentType::Claude => "claude",
            #[cfg(feature = "kiro")]
            AgentType::Kiro => "kiro",
        }
    }
}

/// Normalized execution result with canonical tool names.
///
/// Contains only the analyzed output from execution - tool calls
/// normalized to canonical names. For debug info like stdout,
/// use [`ExecutionOutput`].
#[derive(Debug)]
pub struct NormalizedResult {
    /// Tool calls with canonical names.
    pub tool_calls: Vec<ToolCall>,
    /// Name of the agent that was executed.
    pub agent_name: String,
}

/// Full execution output including debug/presentation info.
///
/// This wraps [`NormalizedResult`] with additional information
/// useful for debugging and display, keeping the core result clean.
#[derive(Debug)]
pub struct ExecutionOutput {
    /// The normalized execution result.
    pub result: NormalizedResult,
    /// Path to the session log file, if available.
    pub session_log_path: Option<std::path::PathBuf>,
    /// Stdout captured from the agent command.
    pub stdout: Option<String>,
    /// The agent process's exit code, when known.
    pub exit_code: Option<i32>,
}

/// The main facade for agent operations.
///
/// This struct provides a unified interface for executing different
/// coding agents and normalizing their results.
pub struct AgentHarness {
    agents: HashMap<AgentType, Arc<dyn Agent>>,
    default_agent: AgentType,
}

impl AgentHarness {
    /// Create a new agent harness with default agents registered.
    pub fn new() -> Self {
        let mut agents: HashMap<AgentType, Arc<dyn Agent>> = HashMap::new();

        // Register built-in agents
        agents.insert(AgentType::Claude, Arc::new(ClaudeAdapter::new()));
        #[cfg(feature = "kiro")]
        agents.insert(AgentType::Kiro, Arc::new(KiroAdapter::new()));

        Self {
            agents,
            default_agent: AgentType::Claude,
        }
    }

    /// Execute an agent and return full execution output.
    ///
    /// Tool calls are automatically converted to canonical names.
    /// Returns [`ExecutionOutput`] containing both the normalized result
    /// and debug info (stdout, session log path).
    pub fn execute(
        &self,
        agent_type: Option<AgentType>,
        prompt: &str,
        config: ExecutionConfig,
    ) -> Result<ExecutionOutput> {
        let (agent, raw_result) = self.start(agent_type, prompt, &config)?;

        // Parse and normalize tool calls
        let normalized_calls = Self::parse_and_normalize(agent.as_ref(), &raw_result)?;

        Ok(ExecutionOutput {
            result: NormalizedResult {
                tool_calls: normalized_calls,
                agent_name: agent.name().to_string(),
            },
            session_log_path: raw_result.session_log_path,
            stdout: raw_result.stdout,
            exit_code: raw_result.exit_code,
        })
    }

    /// Like [`execute`](Self::execute), but returns the run's decoded session
    /// ([`Trace`], tool names canonical) with the raw result, so it is read once.
    pub fn execute_trace(
        &self,
        agent_type: Option<AgentType>,
        prompt: &str,
        config: ExecutionConfig,
    ) -> Result<(RawExecutionResult, Trace)> {
        let (agent, raw) = self.start(agent_type, prompt, &config)?;
        let trace = Self::trace_of(agent.as_ref(), &raw)?;
        Ok((raw, trace))
    }

    fn start(
        &self,
        agent_type: Option<AgentType>,
        prompt: &str,
        config: &ExecutionConfig,
    ) -> Result<(&Arc<dyn Agent>, RawExecutionResult)> {
        let agent = self.resolve(agent_type)?;
        if !agent.is_available() {
            bail!(
                "Agent '{}' is not available on this system",
                agent.name()
            );
        }
        let raw = agent.execute(prompt, config)?;
        Ok((agent, raw))
    }

    /// The decoded session of a finished run ([`Trace`], tool names canonical): for Claude
    /// the main log plus every subagent transcript, read once. Like
    /// [`collect_tool_calls`](Self::collect_tool_calls), whose calls are its
    /// [`Trace::tool_calls`].
    pub fn collect_trace(&self, agent_type: Option<AgentType>, raw: &RawExecutionResult) -> Result<Trace> {
        Self::trace_of(self.resolve(agent_type)?.as_ref(), raw)
    }

    /// [`collect_trace`](Self::collect_trace) of an existing session log, for `analyze`.
    pub fn parse_session_trace(&self, agent_type: Option<AgentType>, session_log: &Path) -> Result<Trace> {
        let raw = RawExecutionResult {
            session_log_path: Some(session_log.to_path_buf()),
            stdout: None,
            agent_context: None,
            exit_code: None,
        };
        self.collect_trace(agent_type, &raw)
    }

    fn trace_of(agent: &dyn Agent, raw: &RawExecutionResult) -> Result<Trace> {
        let mut trace = agent.parse_trace(raw)?;
        let mapping = agent.tool_mapping();
        trace.normalize(|name| mapping.to_canonical(name));
        Ok(trace)
    }

    /// The authoritative tool calls for a finished run.
    ///
    /// Re-parses the agent's session (for Claude: the main log plus every
    /// subagent transcript, with outcomes joined) and normalizes names to
    /// canonical form, keeping `id`, `outcome` and `agent`. Call this after
    /// the process has exited, e.g. after [`StreamHandle::wait`]; the live
    /// stream is for display only.
    ///
    /// This does not check `is_available()`, so it also works for `analyze`.
    pub fn collect_tool_calls(
        &self,
        agent_type: Option<AgentType>,
        raw: &RawExecutionResult,
    ) -> Result<Vec<ToolCall>> {
        let agent = self.resolve(agent_type)?;
        Self::parse_and_normalize(agent.as_ref(), raw)
    }

    /// Parse an existing session log for `analyze`: like
    /// [`collect_tool_calls`](Self::collect_tool_calls) with only a log path.
    ///
    /// For Claude this includes subagent transcripts next to the log.
    pub fn parse_session_file(
        &self,
        agent_type: Option<AgentType>,
        session_log: &Path,
    ) -> Result<Vec<ToolCall>> {
        let raw = RawExecutionResult {
            session_log_path: Some(session_log.to_path_buf()),
            stdout: None,
            agent_context: None,
            exit_code: None,
        };
        self.collect_tool_calls(agent_type, &raw)
    }

    fn resolve(&self, agent_type: Option<AgentType>) -> Result<&Arc<dyn Agent>> {
        let agent_type = agent_type.unwrap_or(self.default_agent);
        self.agents
            .get(&agent_type)
            .ok_or_else(|| anyhow::anyhow!("Agent not registered: {:?}", agent_type))
    }

    fn parse_and_normalize(agent: &dyn Agent, raw: &RawExecutionResult) -> Result<Vec<ToolCall>> {
        let calls = agent.parse_session(raw)?;
        Ok(normalize_tool_calls(&calls, agent.tool_mapping()))
    }

    /// Execute an agent in streaming mode, returning a handle for live events.
    ///
    /// Tool calls are emitted as raw agent names through the `StreamHandle`'s
    /// receiver. Use the agent's `tool_mapping()` to normalize names when consuming.
    ///
    /// Currently only supports the Claude agent.
    pub fn execute_streaming(
        &self,
        agent_type: Option<AgentType>,
        prompt: &str,
        config: ExecutionConfig,
    ) -> Result<StreamHandle> {
        let agent_type = agent_type.unwrap_or(self.default_agent);

        let agent = self
            .agents
            .get(&agent_type)
            .ok_or_else(|| anyhow::anyhow!("Agent not registered: {:?}", agent_type))?;

        if !agent.is_available() {
            bail!(
                "Agent '{}' is not available on this system",
                agent.name()
            );
        }

        streaming::execute_streaming(prompt, &config)
    }

    /// Get an agent by type.
    pub fn get_agent(&self, agent_type: AgentType) -> Option<&Arc<dyn Agent>> {
        self.agents.get(&agent_type)
    }

    /// Grade content using the specified agent.
    ///
    /// Resolves the agent type and delegates to [`Agent::grade()`].
    /// This is a lightweight invocation that only returns the text response,
    /// without session log tracking.
    pub fn grade(
        &self,
        agent_type: Option<AgentType>,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<String> {
        let agent_type = agent_type.unwrap_or(self.default_agent);
        let agent = self
            .agents
            .get(&agent_type)
            .ok_or_else(|| anyhow::anyhow!("Agent not registered: {:?}", agent_type))?;

        if !agent.is_available() {
            bail!(
                "Agent '{}' is not available on this system",
                agent.name()
            );
        }

        agent.grade(prompt, model)
    }

    /// List all registered agents.
    pub fn registered_agents(&self) -> Vec<&'static str> {
        self.agents.values().map(|a| a.name()).collect()
    }
}

impl Default for AgentHarness {
    fn default() -> Self {
        Self::new()
    }
}

/// Map agent-native tool names to canonical names.
///
/// Only `name` changes; `id`, `outcome`, `agent`, params and timestamp are
/// kept. Unmapped names pass through unchanged.
pub(crate) fn normalize_tool_calls(calls: &[ToolCall], mapping: &ToolNameMapping) -> Vec<ToolCall> {
    calls
        .iter()
        .map(|call| ToolCall {
            name: mapping.to_canonical(&call.name),
            ..call.clone()
        })
        .collect()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_type_from_str_unknown() {
        assert_eq!(AgentType::from_str("unknown"), None);
        assert_eq!(AgentType::from_str(""), None);
    }

    #[test]
    fn test_harness_registers_claude() {
        let harness = AgentHarness::new();
        let claude = harness.get_agent(AgentType::Claude).expect("claude should be registered");
        assert_eq!(claude.name(), "claude");
        assert!(harness.registered_agents().contains(&"claude"));
    }

    #[test]
    fn test_normalize_keeps_id_outcome_agent() {
        use crate::parser::{AgentRef, ToolOutcome};
        let mut mapping = ToolNameMapping::new();
        mapping.add("fs_read", "Read");
        let call = ToolCall {
            id: Some("x".into()),
            outcome: Some(ToolOutcome::Denied),
            agent: Some(AgentRef { agent_type: "t".into(), id: "a".into(), depth: 2 }),
            ..ToolCall::new("fs_read", serde_json::json!({"p": 1}), "ts")
        };
        let out = normalize_tool_calls(&[call], &mapping);
        assert_eq!(out[0].name, "Read");
        assert_eq!(out[0].id.as_deref(), Some("x"));
        assert_eq!(out[0].outcome, Some(ToolOutcome::Denied));
        assert_eq!(out[0].agent.as_ref().unwrap().depth, 2);
        assert_eq!(out[0].timestamp, "ts");
    }

    #[test]
    fn test_parse_session_file_includes_subagents_and_outcomes() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "tests/fixtures/claude-2.1.332/subagents/22222222-0000-4000-8000-000000000002.jsonl",
        );
        let calls = AgentHarness::new()
            .parse_session_file(Some(AgentType::Claude), &path)
            .unwrap();
        assert_eq!(calls.len(), 7);
        assert!(calls.iter().any(|c| c.agent.as_ref().is_some_and(|a| a.depth == 2)));
        assert!(calls.iter().all(|c| c.agent.is_some() || c.outcome.is_some()));
    }

    #[cfg(feature = "kiro")]
    mod kiro_tests {
        use super::*;

        #[test]
        fn test_agent_type_from_str_kiro_case_insensitive() {
            for name in &["kiro", "KIRO", "Kiro", "KiRo"] {
                assert_eq!(AgentType::from_str(name), Some(AgentType::Kiro), "failed for {:?}", name);
            }
        }

        #[test]
        fn test_agent_type_as_str_kiro() {
            assert_eq!(AgentType::Kiro.as_str(), "kiro");
        }

        #[test]
        fn test_harness_registers_kiro() {
            let harness = AgentHarness::new();
            let kiro = harness.get_agent(AgentType::Kiro).expect("kiro should be registered");
            assert_eq!(kiro.name(), "kiro");
            assert!(harness.registered_agents().contains(&"kiro"));
        }

        #[test]
        fn test_execute_returns_error_when_agent_unavailable() {
            let harness = AgentHarness::new();
            let agent = harness.get_agent(AgentType::Kiro).unwrap();

            if !agent.is_available() {
                let config = ExecutionConfig::new();
                let result = harness.execute(Some(AgentType::Kiro), "test prompt", config);
                let err_msg = result.unwrap_err().to_string();
                assert!(
                    err_msg.contains("not available"),
                    "Expected 'not available' error, got: {}", err_msg
                );
            }
        }

        #[test]
        fn test_grade_returns_error_when_agent_unavailable() {
            let harness = AgentHarness::new();
            let agent = harness.get_agent(AgentType::Kiro).unwrap();

            if !agent.is_available() {
                let result = harness.grade(Some(AgentType::Kiro), "test prompt", None);
                let err_msg = result.unwrap_err().to_string();
                assert!(
                    err_msg.contains("not available"),
                    "Expected 'not available' error, got: {}", err_msg
                );
            }
        }
    }
}

