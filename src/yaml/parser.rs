//! YAML parsing and tool name resolution.
//!
//! This module handles YAML deserialization and string-to-Tool enum conversion.
//! All string parsing logic (case handling, aliases) lives here.

use crate::fluent::{OrderRef, OutcomeFilter, Ref, Tool, ToolSel};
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

/// One value or a list of values (`tool: Edit` or `tool: [Edit, Write]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    /// The values as a slice-like vector of references.
    pub fn as_vec(&self) -> Vec<&T> {
        match self {
            OneOrMany::One(v) => vec![v],
            OneOrMany::Many(vs) => vs.iter().collect(),
        }
    }
}

impl From<&str> for OneOrMany<String> {
    fn from(s: &str) -> Self {
        OneOrMany::One(s.to_string())
    }
}

/// The reference of `called_after` / `called_before`: a tool name (or list),
/// or `{tool, params, ref: first|last|any, outcome}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum OrderSpec {
    /// `called_after: Read` or `called_after: [Read, Grep]`.
    Tool(OneOrMany<String>),
    /// `called_after: {tool: Bash, params: {command: test}, ref: last}`.
    Detailed {
        tool: OneOrMany<String>,
        #[serde(default)]
        params: Option<HashMap<String, String>>,
        #[serde(default, rename = "ref")]
        which: Option<Ref>,
        #[serde(default)]
        outcome: Option<OneOrMany<OutcomeFilter>>,
    },
}

impl OrderSpec {
    /// The reference tool name(s).
    pub fn tool(&self) -> &OneOrMany<String> {
        match self {
            OrderSpec::Tool(t) => t,
            OrderSpec::Detailed { tool, .. } => tool,
        }
    }

    /// The reference params, if any.
    pub fn params(&self) -> Option<&HashMap<String, String>> {
        match self {
            OrderSpec::Tool(_) => None,
            OrderSpec::Detailed { params, .. } => params.as_ref(),
        }
    }

    /// Resolve into a fluent [`OrderRef`].
    pub fn to_order_ref(&self) -> Result<OrderRef, YamlError> {
        let tools = parse_tool_sels(self.tool())?;
        Ok(match self {
            OrderSpec::Tool(_) => OrderRef {
                tools,
                params: None,
                which: None,
                outcomes: Vec::new(),
            },
            OrderSpec::Detailed { params, which, outcome, .. } => OrderRef {
                tools,
                params: params.clone(),
                which: *which,
                outcomes: outcome
                    .as_ref()
                    .map(|o| o.as_vec().into_iter().copied().collect())
                    .unwrap_or_default(),
            },
        })
    }
}

impl From<&str> for OrderSpec {
    fn from(s: &str) -> Self {
        OrderSpec::Tool(s.into())
    }
}

/// `file_contains: {path, pattern}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FileContains {
    /// File path, relative to the workdir (or absolute).
    pub path: String,
    /// Regex (unanchored), else glob, else exact match against the contents.
    pub pattern: String,
}

/// Parse a `tool:` value into selectors.
pub fn parse_tool_sels(tools: &OneOrMany<String>) -> Result<Vec<ToolSel>, YamlError> {
    let names = tools.as_vec();
    if names.is_empty() {
        return Err(YamlError::UnknownTool(String::new()));
    }
    names.into_iter().map(|n| parse_tool_sel(n)).collect()
}

/// A single assertion about tool usage, stdout, or the workspace's files.
///
/// Exactly one kind per assertion: `tool`, `stdout`, `file_changed`,
/// `file_unchanged`, `file_read`, `file_not_read`, or `file_contains`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    /// Stable id for reports (default: the generated description).
    #[serde(default)]
    pub id: Option<String>,
    /// Tool name or list of names (case-insensitive, supports aliases and
    /// `mcp__*`). A call matches if it is any of them.
    #[serde(default)]
    pub tool: Option<OneOrMany<String>>,
    /// Whether this tool should be called (default: true).
    #[serde(default = "default_true")]
    pub called: bool,
    /// Parameter patterns to match. Each is tried as an unanchored regex, then
    /// (if not a valid regex) as an anchored glob, then as an exact string.
    #[serde(default)]
    pub params: Option<HashMap<String, String>>,
    /// Only calls with this outcome (or any of these): `success`, `error`,
    /// `denied`, `not_denied`, `any` (default).
    #[serde(default)]
    pub outcome: Option<OneOrMany<OutcomeFilter>>,
    /// Agent scope: a subagent type, `any`, or `main`. Default: every agent
    /// for negative forms (`called: false`, the `max_calls` bound,
    /// `file_not_read`), the main agent for everything else.
    #[serde(default)]
    pub in_agent: Option<String>,
    /// Assert a matching call comes after the LAST reference call (`ref: last`).
    #[serde(default)]
    pub called_after: Option<OrderSpec>,
    /// Assert a matching call comes before the FIRST reference call (`ref: first`).
    #[serde(default)]
    pub called_before: Option<OrderSpec>,
    /// Assert exact number of times the tool was called.
    #[serde(default)]
    pub call_count: Option<u32>,
    /// Assert maximum number of times the tool can be called.
    #[serde(default)]
    pub max_calls: Option<u32>,
    /// Assert minimum number of times the tool must be called.
    #[serde(default)]
    pub min_calls: Option<u32>,
    /// Assert parameters for specific call indices (1-based).
    #[serde(default)]
    pub nth_call_params: Option<HashMap<u32, HashMap<String, String>>>,
    /// Assert parameters for the first call.
    #[serde(default)]
    pub first_call_params: Option<HashMap<String, String>>,
    /// Assert parameters for the last call.
    #[serde(default)]
    pub last_call_params: Option<HashMap<String, String>>,
    /// Stdout assertion constraints. If present, this is a stdout assertion.
    #[serde(default)]
    pub stdout: Option<StdoutConstraints>,
    /// Some file matching this glob (workdir-relative, `**` crosses dirs) was
    /// added, modified or deleted. Needs a workspace snapshot.
    #[serde(default)]
    pub file_changed: Option<String>,
    /// No file matching this glob was added, modified or deleted.
    #[serde(default)]
    pub file_unchanged: Option<String>,
    /// Some Read / Grep / Glob / NotebookRead call touched a matching path.
    #[serde(default)]
    pub file_read: Option<String>,
    /// No Read / Grep / Glob / NotebookRead call touched a matching path.
    #[serde(default)]
    pub file_not_read: Option<String>,
    /// The final file contents match a pattern.
    #[serde(default)]
    pub file_contains: Option<FileContains>,
}

impl Default for Assertion {
    fn default() -> Self {
        Self {
            id: None,
            tool: None,
            called: true,
            params: None,
            outcome: None,
            in_agent: None,
            called_after: None,
            called_before: None,
            call_count: None,
            max_calls: None,
            min_calls: None,
            nth_call_params: None,
            first_call_params: None,
            last_call_params: None,
            stdout: None,
            file_changed: None,
            file_unchanged: None,
            file_read: None,
            file_not_read: None,
            file_contains: None,
        }
    }
}

/// The kind of an [`Assertion`], by which key it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssertionKind {
    Tool,
    Stdout,
    FileChanged,
    FileUnchanged,
    FileRead,
    FileNotRead,
    FileContains,
}

impl Assertion {
    /// The assertion's kinds (valid assertions have exactly one).
    pub fn kinds(&self) -> Vec<AssertionKind> {
        let mut k = Vec::new();
        if self.tool.is_some() {
            k.push(AssertionKind::Tool);
        }
        if self.stdout.is_some() {
            k.push(AssertionKind::Stdout);
        }
        if self.file_changed.is_some() {
            k.push(AssertionKind::FileChanged);
        }
        if self.file_unchanged.is_some() {
            k.push(AssertionKind::FileUnchanged);
        }
        if self.file_read.is_some() {
            k.push(AssertionKind::FileRead);
        }
        if self.file_not_read.is_some() {
            k.push(AssertionKind::FileNotRead);
        }
        if self.file_contains.is_some() {
            k.push(AssertionKind::FileContains);
        }
        k
    }

    /// Whether this assertion needs the workspace change set.
    pub fn needs_snapshot(&self) -> bool {
        self.file_changed.is_some() || self.file_unchanged.is_some()
    }

    /// Check for invalid key combinations and unknown tool names.
    pub fn validate(&self) -> Result<(), String> {
        let kinds = self.kinds();
        let kind = match kinds.as_slice() {
            [] => {
                return Err("assertion must have one of: tool, stdout, file_changed, \
                            file_unchanged, file_read, file_not_read, file_contains"
                    .to_string())
            }
            [k] => *k,
            _ => {
                return Err(format!(
                    "assertion has more than one kind ({:?}); split it into separate assertions",
                    kinds
                ))
            }
        };

        let tool_only = [
            ("called_after", self.called_after.is_some()),
            ("called_before", self.called_before.is_some()),
            ("params", self.params.is_some()),
            ("outcome", self.outcome.is_some()),
            ("call_count", self.call_count.is_some()),
            ("min_calls", self.min_calls.is_some()),
            ("max_calls", self.max_calls.is_some()),
            ("nth_call_params", self.nth_call_params.is_some()),
            ("first_call_params", self.first_call_params.is_some()),
            ("last_call_params", self.last_call_params.is_some()),
            ("called", !self.called),
        ];
        if kind != AssertionKind::Tool {
            if let Some((key, _)) = tool_only.iter().find(|(_, set)| *set) {
                return Err(format!("'{key}' only applies to 'tool' assertions"));
            }
            let scoped = matches!(kind, AssertionKind::FileRead | AssertionKind::FileNotRead);
            if self.in_agent.is_some() && !scoped {
                return Err("'in_agent' only applies to 'tool', 'file_read' and 'file_not_read'".to_string());
            }
            return Ok(());
        }

        let tools = parse_tool_sels(self.tool.as_ref().unwrap()).map_err(|e| e.to_string())?;

        // called: false is mutually exclusive with count assertions
        if !self.called {
            if self.call_count.is_some() {
                return Err("'called: false' cannot be combined with 'call_count'".to_string());
            }
            if self.min_calls.is_some() {
                return Err("'called: false' cannot be combined with 'min_calls'".to_string());
            }
            if self.max_calls.is_some() && self.max_calls != Some(0) {
                return Err(
                    "'called: false' cannot be combined with 'max_calls' (except max_calls: 0)"
                        .to_string(),
                );
            }
        }

        for (key, spec) in [("called_after", &self.called_after), ("called_before", &self.called_before)] {
            let Some(spec) = spec else { continue };
            let r = spec
                .to_order_ref()
                .map_err(|e| format!("in '{key}': {e}"))?;
            let same_tools = r.tools.len() == tools.len() && r.tools.iter().all(|t| tools.contains(t));
            if same_tools && self.params.is_none() && r.params.is_none() {
                return Err(format!(
                    "'{key}' references the same tool without params on either side; \
                     a call is never its own reference, so add params to tell them apart"
                ));
            }
        }
        Ok(())
    }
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
/// - A top-level key is unknown (e.g. a typo like `fixtrue:`)
///
/// # Example
///
/// ```rust,ignore
/// let test = load_test("tests/read_file.yaml")?;
/// println!("Running: {}", test.name);
/// ```
pub fn load_test(path: &Path) -> Result<Test> {
    let content = fs::read_to_string(path).context("Failed to read test file")?;
    super::test_options::check_top_level_keys(&content)?;
    let test: Test = serde_yaml::from_str(&content).context("Failed to parse YAML")?;
    test.validate()?;
    Ok(test)
}

impl Test {
    /// Validate every assertion (key combinations, tool names, self-references).
    pub fn validate(&self) -> Result<()> {
        for (i, a) in self.assertions.iter().enumerate() {
            if let Err(e) = a.validate() {
                let id = a.id.as_deref().map(|s| format!(" ({s})")).unwrap_or_default();
                anyhow::bail!("assertion #{}{}: {}", i + 1, id, e);
            }
        }
        Ok(())
    }

    /// Whether any assertion needs a workspace snapshot (`file_changed` /
    /// `file_unchanged`).
    pub fn needs_snapshot(&self) -> bool {
        self.assertions.iter().any(Assertion::needs_snapshot)
    }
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
        assert_eq!(assertion.tool, Some("Read".into()));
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

    /// Every `*.aptitude.y*ml` under `examples/` (except `_incoming/`) loads
    /// and validates.
    #[test]
    fn all_example_tests_load_and_validate() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut n = 0;
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_entry(|e| e.file_name() != "_incoming")
            .filter_map(Result::ok)
        {
            let name = entry.file_name().to_string_lossy();
            if name.ends_with(".aptitude.yaml") || name.ends_with(".aptitude.yml") {
                load_test(entry.path()).unwrap_or_else(|e| panic!("{}: {e:#}", entry.path().display()));
                n += 1;
            }
        }
        assert!(n >= 8, "found only {n} example tests");
    }

    #[test]
    fn test_deserialize_new_shapes() {
        let yaml = r#"
id: lint-ran
tool: [Edit, Write]
outcome: [success, not_denied]
in_agent: any
called_after: {tool: [Bash], params: {command: test}, ref: any, outcome: success}
called_before: Read
"#;
        let a: Assertion = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(a.id.as_deref(), Some("lint-ran"));
        assert_eq!(a.tool, Some(OneOrMany::Many(vec!["Edit".into(), "Write".into()])));
        assert_eq!(
            a.outcome,
            Some(OneOrMany::Many(vec![OutcomeFilter::Success, OutcomeFilter::NotDenied]))
        );
        let r = a.called_after.as_ref().unwrap().to_order_ref().unwrap();
        assert_eq!(r.which, Some(Ref::Any));
        assert_eq!(r.outcomes, vec![OutcomeFilter::Success]);
        assert_eq!(a.called_before, Some(OrderSpec::Tool("Read".into())));
        a.validate().unwrap();

        let a: Assertion = serde_yaml::from_str("file_contains: {path: a.go, pattern: x}").unwrap();
        assert_eq!(a.file_contains.unwrap().path, "a.go");
        assert!(serde_yaml::from_str::<Assertion>("tool: Read\noutcome: denid").is_err());
    }
}
