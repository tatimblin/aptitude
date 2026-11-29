//! YAML parsing and tool name resolution.
//!
//! This module handles YAML deserialization and string-to-Tool enum conversion.
//! All string parsing logic (case handling, aliases) lives here.

use crate::fluent::{Tool, ToolSel};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Error type for YAML parsing issues.
#[derive(Debug, thiserror::Error)]
pub enum YamlError {
    #[error(
        "Unknown tool: '{0}'. Available tools: {}. MCP tools use the form mcp__<server>__<tool>",
        available_tools()
    )]
    UnknownTool(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("YAML parse error: {0}")]
    Yaml(#[from] serde_yaml::Error),
}

/// Comma-separated list of every known tool name, generated from [`Tool::all`].
pub fn available_tools() -> String {
    Tool::all()
        .iter()
        .map(|t| t.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A test loaded from YAML.
#[derive(Debug, Deserialize)]
pub struct Test {
    /// Human-readable name for this test.
    pub name: String,
    /// The prompt to send to the agent.
    pub prompt: String,
    /// Agent to use for this test (defaults to "claude").
    #[serde(default)]
    pub agent: Option<String>,
    /// List of assertions to evaluate.
    pub assertions: Vec<Assertion>,
    // Run options (fixture, context, git, permission_mode, ...) live in
    // `TestOptions` (test_options.rs), deserialized from the same file, so
    // existing `Test { .. }` literals keep compiling.
}

/// A single assertion about tool usage or stdout.
#[derive(Debug, Deserialize)]
pub struct Assertion {
    /// Tool name (case-insensitive, supports aliases). Optional if using stdout assertion.
    pub tool: Option<String>,
    /// Whether this tool should be called (default: true).
    #[serde(default = "default_true")]
    pub called: bool,
    /// Parameter patterns to match. Each is tried as an unanchored regex, then
    /// (if not a valid regex) as an anchored glob, then as an exact string.
    pub params: Option<HashMap<String, String>>,
    /// Assert this tool is called after another tool.
    pub called_after: Option<String>,
    /// Assert this tool is called before another tool.
    pub called_before: Option<String>,
    /// Assert exact number of times the tool was called.
    pub call_count: Option<u32>,
    /// Assert maximum number of times the tool can be called.
    pub max_calls: Option<u32>,
    /// Assert minimum number of times the tool must be called.
    pub min_calls: Option<u32>,
    /// Assert parameters for specific call indices (1-based).
    pub nth_call_params: Option<HashMap<u32, HashMap<String, String>>>,
    /// Assert parameters for the first call.
    pub first_call_params: Option<HashMap<String, String>>,
    /// Assert parameters for the last call.
    pub last_call_params: Option<HashMap<String, String>>,
    /// Stdout assertion constraints. If present, this is a stdout assertion.
    pub stdout: Option<StdoutConstraints>,
}

/// Constraints for stdout assertions (LLM-graded review).
#[derive(Debug, Deserialize, Clone)]
pub struct StdoutConstraints {
    /// Natural language criteria for grading stdout.
    pub review: String,
    /// Minimum score to pass (1-10, default: 7).
    #[serde(default = "default_threshold")]
    pub threshold: u32,
    /// Model to use for grading (passed as `--model` to the grading agent).
    pub model: Option<String>,
    /// Agent to use for grading (default: uses the test's agent).
    pub agent: Option<String>,
}

fn default_threshold() -> u32 {
    7
}

fn default_true() -> bool {
    true
}

/// Load a test from a YAML file.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The YAML is malformed
///
/// # Example
///
/// ```rust,ignore
/// let test = load_test("tests/read_file.yaml")?;
/// println!("Running: {}", test.name);
/// ```
pub fn load_test(path: &Path) -> Result<Test> {
    let content = fs::read_to_string(path).context("Failed to read test file")?;
    let test: Test = serde_yaml::from_str(&content).context("Failed to parse YAML")?;
    Ok(test)
}

/// Parse a tool name string into a Tool enum.
///
/// This function handles:
/// - Case-insensitive matching (read, READ, Read all work)
/// - Legacy snake_case aliases (read_file -> Read)
///
/// # Errors
///
/// Returns `YamlError::UnknownTool` if the string doesn't match any known tool.
///
/// # Example
///
/// ```rust
/// use aptitude::yaml::parse_tool_name;
/// use aptitude::Tool;
///
/// assert_eq!(parse_tool_name("Read").unwrap(), Tool::Read);
/// assert_eq!(parse_tool_name("read").unwrap(), Tool::Read);
/// assert_eq!(parse_tool_name("read_file").unwrap(), Tool::Read);
/// ```
pub fn parse_tool_name(s: &str) -> Result<Tool, YamlError> {
    // Case-insensitive exact matches first
    match s.to_lowercase().as_str() {
        // Primary names (match JSONL output)
        "read" => Ok(Tool::Read),
        "write" => Ok(Tool::Write),
        "edit" => Ok(Tool::Edit),
        "bash" => Ok(Tool::Bash),
        "glob" => Ok(Tool::Glob),
        "grep" => Ok(Tool::Grep),
        "task" => Ok(Tool::Task),
        "webfetch" => Ok(Tool::WebFetch),
        "websearch" => Ok(Tool::WebSearch),
        "notebookedit" => Ok(Tool::NotebookEdit),
        "askuserquestion" => Ok(Tool::AskUserQuestion),
        "todowrite" => Ok(Tool::TodoWrite),
        "killshell" => Ok(Tool::KillShell),
        "taskoutput" => Ok(Tool::TaskOutput),
        "skill" => Ok(Tool::Skill),
        "agent" => Ok(Tool::Agent),

        // Legacy snake_case aliases (for backward compatibility)
        "read_file" => Ok(Tool::Read),
        "write_file" => Ok(Tool::Write),
        "edit_file" => Ok(Tool::Edit),
        "execute_command" => Ok(Tool::Bash),
        "glob_files" => Ok(Tool::Glob),
        "search_files" => Ok(Tool::Grep),
        "web_fetch" => Ok(Tool::WebFetch),
        "web_search" => Ok(Tool::WebSearch),
        "notebook_edit" => Ok(Tool::NotebookEdit),
        "ask_user" | "ask_user_question" => Ok(Tool::AskUserQuestion),
        "todo_write" => Ok(Tool::TodoWrite),
        "kill_shell" => Ok(Tool::KillShell),
        "task_output" => Ok(Tool::TaskOutput),

        _ => Err(YamlError::UnknownTool(s.to_string())),
    }
}

/// Parse a tool name string into a [`ToolSel`].
///
/// - Known names and aliases (as accepted by [`parse_tool_name`]) become
///   `ToolSel::Known`.
/// - Names starting with `mcp__` become `ToolSel::Name`, matched verbatim.
/// - Anything else is `YamlError::UnknownTool`: a typo under `called: false`
///   would otherwise pass silently.
///
/// # Example
///
/// ```rust
/// use aptitude::yaml::parse_tool_sel;
/// use aptitude::{Tool, ToolSel};
///
/// assert_eq!(parse_tool_sel("read").unwrap(), ToolSel::Known(Tool::Read));
/// assert_eq!(
///     parse_tool_sel("mcp__github__create_issue").unwrap(),
///     ToolSel::Name("mcp__github__create_issue".to_string())
/// );
/// assert!(parse_tool_sel("Raed").is_err());
/// ```
pub fn parse_tool_sel(s: &str) -> Result<ToolSel, YamlError> {
    match parse_tool_name(s) {
        Ok(tool) => Ok(ToolSel::Known(tool)),
        Err(_) if s.starts_with("mcp__") && s.len() > "mcp__".len() => {
            Ok(ToolSel::Name(s.to_string()))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_tool_name_agent() {
        assert_eq!(parse_tool_name("Agent").unwrap(), Tool::Agent);
        assert_eq!(parse_tool_name("agent").unwrap(), Tool::Agent);
    }

    #[test]
    fn test_parse_tool_sel() {
        assert_eq!(parse_tool_sel("Agent").unwrap(), ToolSel::Known(Tool::Agent));
        assert_eq!(parse_tool_sel("task").unwrap(), ToolSel::Known(Tool::Task));
        assert_eq!(parse_tool_sel("read_file").unwrap(), ToolSel::Known(Tool::Read));
        assert_eq!(
            parse_tool_sel("mcp__x__y").unwrap(),
            ToolSel::Name("mcp__x__y".to_string())
        );
        assert!(parse_tool_sel("mcp__").is_err());
        let err = parse_tool_sel("Raed").unwrap_err().to_string();
        assert!(err.contains("Raed") && err.contains("Read"), "{err}");
        assert!(err.contains("mcp__<server>__<tool>"), "{err}");
    }

    #[test]
    fn test_unknown_tool_error_lists_every_tool() {
        let msg = YamlError::UnknownTool("Nope".to_string()).to_string();
        for tool in Tool::all() {
            assert!(msg.contains(tool.as_str()), "missing {} in: {}", tool, msg);
        }
    }

    #[test]
    fn test_parse_tool_name_primary() {
        assert_eq!(parse_tool_name("Read").unwrap(), Tool::Read);
        assert_eq!(parse_tool_name("Write").unwrap(), Tool::Write);
        assert_eq!(parse_tool_name("Bash").unwrap(), Tool::Bash);
        assert_eq!(parse_tool_name("WebFetch").unwrap(), Tool::WebFetch);
    }

    #[test]
    fn test_parse_tool_name_case_insensitive() {
        assert_eq!(parse_tool_name("read").unwrap(), Tool::Read);
        assert_eq!(parse_tool_name("READ").unwrap(), Tool::Read);
        assert_eq!(parse_tool_name("ReAd").unwrap(), Tool::Read);
    }

    #[test]
    fn test_parse_tool_name_aliases() {
        assert_eq!(parse_tool_name("read_file").unwrap(), Tool::Read);
        assert_eq!(parse_tool_name("write_file").unwrap(), Tool::Write);
        assert_eq!(parse_tool_name("execute_command").unwrap(), Tool::Bash);
        assert_eq!(parse_tool_name("search_files").unwrap(), Tool::Grep);
    }

    #[test]
    fn test_parse_tool_name_unknown() {
        assert!(parse_tool_name("unknown_tool").is_err());
        assert!(parse_tool_name("").is_err());
    }

    #[test]
    fn test_deserialize_assertion() {
        let yaml = r#"
tool: Read
called: true
params:
  file_path: "*.txt"
"#;
        let assertion: Assertion = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(assertion.tool, Some("Read".to_string()));
        assert!(assertion.called);
        assert!(assertion.params.is_some());
    }

    #[test]
    fn test_deserialize_stdout_assertion() {
        let yaml = r#"
stdout:
  review: "should confirm success and be concise"
  threshold: 8
  model: "claude-sonnet-4-20250514"
  agent: "claude"
"#;
        let assertion: Assertion = serde_yaml::from_str(yaml).unwrap();
        assert!(assertion.tool.is_none());
        assert!(assertion.stdout.is_some());
        let stdout = assertion.stdout.unwrap();
        assert_eq!(stdout.review, "should confirm success and be concise");
        assert_eq!(stdout.threshold, 8);
        assert_eq!(stdout.model, Some("claude-sonnet-4-20250514".to_string()));
        assert_eq!(stdout.agent, Some("claude".to_string()));
    }

    #[test]
    fn test_deserialize_stdout_assertion_defaults() {
        let yaml = r#"
stdout:
  review: "should say hello"
"#;
        let assertion: Assertion = serde_yaml::from_str(yaml).unwrap();
        let stdout = assertion.stdout.unwrap();
        assert_eq!(stdout.review, "should say hello");
        assert_eq!(stdout.threshold, 7);
        assert!(stdout.model.is_none());
        assert!(stdout.agent.is_none());
    }

    #[test]
    fn test_deserialize_test() {
        let yaml = r#"
name: "Test reading files"
prompt: "Read the config"
assertions:
  - tool: Read
    called: true
"#;
        let test: Test = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(test.name, "Test reading files");
        assert_eq!(test.prompt, "Read the config");
        assert_eq!(test.assertions.len(), 1);
    }

    #[test]
    fn test_default_called_true() {
        let yaml = r#"
tool: Read
"#;
        let assertion: Assertion = serde_yaml::from_str(yaml).unwrap();
        assert!(assertion.called);
    }
}
