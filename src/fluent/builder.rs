//! Fluent assertion builder for execution output.
//!
//! This module provides the core builder types for making assertions about execution:
//! - `expect()` - Entry point for creating assertions from ExecutionOutput
//! - `expect_tools()` - Entry point for creating assertions from tool calls only
//! - `ExecutionExpectation` - Holds execution output and creates specific assertions
//! - `ToolAssertion` - Builder for assertions on a specific tool

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use crate::agents::{Agent, ExecutionOutput};
use crate::parser::{AgentRef, ToolCall, ToolOutcome};
use crate::report::ChangeSet;
use super::files::{FileAssertion, FileCheck};
use super::matchers::params_match_in;
use super::stdout::StdoutAssertion;
use super::{Tool, ToolSel};

/// Result of evaluating an assertion.
#[derive(Debug, Clone)]
pub struct AssertionResult {
    /// Whether the assertion passed.
    pub passed: bool,
    /// Description of what was asserted.
    pub description: String,
    /// Failure reason if the assertion failed.
    pub reason: Option<String>,
}

impl AssertionResult {
    /// Create a passing assertion result.
    pub(crate) fn pass(description: impl Into<String>) -> Self {
        Self {
            passed: true,
            description: description.into(),
            reason: None,
        }
    }

    /// Create a failing assertion result.
    pub(crate) fn fail(description: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            passed: false,
            description: description.into(),
            reason: Some(reason.into()),
        }
    }
}

/// Create an expectation on execution output.
///
/// This is the entry point for the fluent assertion API.
///
/// # Example
///
/// ```rust,ignore
/// use aptitude::{expect, Tool};
///
/// let output = harness.execute(...)?;
/// expect(&output).tool(Tool::Read).to_be_called();
/// expect(&output).stdout().contains("done").to_exist();
/// ```
pub fn expect(output: &ExecutionOutput) -> ExecutionExpectation {
    ExecutionExpectation::new(output)
}

/// Create an expectation on tool calls only (for backward compatibility).
///
/// Use this when you only have tool calls (e.g., from log analysis).
///
/// # Example
///
/// ```rust,ignore
/// use aptitude::{expect_tools, Tool};
///
/// let tool_calls = parse_session("session.jsonl")?;
/// expect_tools(&tool_calls).tool(Tool::Read).to_be_called();
/// ```
pub fn expect_tools(tool_calls: &[ToolCall]) -> ExecutionExpectation {
    ExecutionExpectation::from_tool_calls(tool_calls)
}

// =========================================================================
// Call selection: outcome, agent scope, ordering references
// =========================================================================

/// Filter on how a tool call resolved (`outcome:` in YAML).
///
/// A call whose outcome is unknown (`None`, e.g. no result in the log)
/// fails every filter except [`OutcomeFilter::Any`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeFilter {
    /// The tool ran and succeeded.
    Success,
    /// The tool ran and reported an error (e.g. a non-zero Bash exit).
    Error,
    /// The call was rejected by permissions or the user.
    Denied,
    /// The tool ran: `Success` or `Error`.
    NotDenied,
    /// Any outcome, including unknown (the default).
    Any,
}

impl OutcomeFilter {
    /// Whether a call with this outcome passes the filter.
    pub fn matches(&self, outcome: Option<ToolOutcome>) -> bool {
        match (self, outcome) {
            (OutcomeFilter::Any, _) => true,
            (_, None) => false,
            (OutcomeFilter::Success, Some(o)) => o == ToolOutcome::Success,
            (OutcomeFilter::Error, Some(o)) => o == ToolOutcome::Error,
            (OutcomeFilter::Denied, Some(o)) => o == ToolOutcome::Denied,
            (OutcomeFilter::NotDenied, Some(o)) => o != ToolOutcome::Denied,
        }
    }

    /// The YAML spelling of this filter.
    pub fn as_str(&self) -> &'static str {
        match self {
            OutcomeFilter::Success => "success",
            OutcomeFilter::Error => "error",
            OutcomeFilter::Denied => "denied",
            OutcomeFilter::NotDenied => "not_denied",
            OutcomeFilter::Any => "any",
        }
    }
}

impl From<ToolOutcome> for OutcomeFilter {
    fn from(o: ToolOutcome) -> Self {
        match o {
            ToolOutcome::Success => OutcomeFilter::Success,
            ToolOutcome::Error => OutcomeFilter::Error,
            ToolOutcome::Denied => OutcomeFilter::Denied,
        }
    }
}

/// Which agent's calls an assertion looks at (`in_agent:` in YAML).
///
/// Without an explicit scope, the default depends on the assertion's form:
/// negative forms (`not_to_be_called`, `at_most`, `file_not_read`) look at
/// every agent, so a subagent can't break a rule unnoticed; positive forms
/// (`to_be_called`, `times`, `at_least`, ordering, `nth_call`, `file_read`)
/// look at the main agent only.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AgentScope {
    /// Only the main agent's calls (the default for positive forms).
    #[default]
    Main,
    /// The main agent and every subagent.
    Any,
    /// Only calls made by subagents of this type (e.g. `general-purpose`).
    Type(String),
}

impl AgentScope {
    /// Parse `any`, `main`, or a subagent type.
    pub fn parse(s: &str) -> Self {
        match s {
            "any" => AgentScope::Any,
            "main" => AgentScope::Main,
            other => AgentScope::Type(other.to_string()),
        }
    }

    /// Whether a call made by `agent` (None = main agent) is in scope.
    pub fn matches(&self, agent: Option<&AgentRef>) -> bool {
        match self {
            AgentScope::Main => agent.is_none(),
            AgentScope::Any => true,
            AgentScope::Type(t) => agent.is_some_and(|a| &a.agent_type == t),
        }
    }
}

impl From<&str> for AgentScope {
    fn from(s: &str) -> Self {
        AgentScope::parse(s)
    }
}

/// Which reference call an ordering constraint compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ref {
    /// The first matching reference call (default for `before`).
    First,
    /// The last matching reference call (default for `after`).
    Last,
    /// Any reference call: "after some R" / "before some R" (the pre-0.5 semantics).
    Any,
}

/// The reference side of an ordering constraint: `called_after: R`.
///
/// Reference calls are selected by tool, params and (optionally) outcome,
/// within the asserting call's agent scope.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderRef {
    /// Tools that count as the reference.
    pub tools: Vec<ToolSel>,
    /// Parameter patterns the reference call must match.
    pub params: Option<HashMap<String, String>>,
    /// Which reference call to compare against (None = direction default).
    pub which: Option<Ref>,
    /// Outcome filter for the reference (empty = any).
    pub outcomes: Vec<OutcomeFilter>,
}

impl OrderRef {
    /// A reference to any call of `tool`, with the direction's default `Ref`.
    pub fn tool(tool: impl Into<ToolSel>) -> Self {
        Self {
            tools: vec![tool.into()],
            params: None,
            which: None,
            outcomes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    After,
    Before,
}

/// The matching logic shared by assertions and references.
struct CallFilter<'a> {
    tools: &'a [ToolSel],
    params: Option<&'a HashMap<String, String>>,
    outcomes: &'a [OutcomeFilter],
    scope: &'a AgentScope,
    workdir: Option<&'a Path>,
}

impl CallFilter<'_> {
    fn matches(&self, call: &ToolCall) -> bool {
        self.tools.iter().any(|s| s.matches(&call.name))
            && self.scope.matches(call.agent.as_ref())
            && (self.outcomes.is_empty() || self.outcomes.iter().any(|o| o.matches(call.outcome)))
            && self
                .params
                .is_none_or(|p| params_match_in(p, &call.params, self.workdir))
    }

    fn indices(&self, calls: &[ToolCall]) -> Vec<usize> {
        calls
            .iter()
            .enumerate()
            .filter(|(_, c)| self.matches(c))
            .map(|(i, _)| i)
            .collect()
    }
}

/// `Edit|Write` for a list of selectors.
pub(crate) fn tools_label(tools: &[ToolSel]) -> String {
    tools.iter().map(|t| t.as_str()).collect::<Vec<_>>().join("|")
}

fn params_label(params: &HashMap<String, String>) -> String {
    let mut parts: Vec<String> = params.iter().map(|(k, v)| format!("{}='{}'", k, v)).collect();
    parts.sort();
    parts.join(", ")
}

// =========================================================================
// ExecutionExpectation
// =========================================================================

/// Holds execution output and creates specific assertions.
///
/// This is the starting point for building assertions. Call `.tool()` to
/// create a `ToolAssertion` for a specific tool type, or `.stdout()` to
/// create a `StdoutAssertion` for stdout content.
#[derive(Clone)]
pub struct ExecutionExpectation {
    tool_calls: Vec<ToolCall>,
    stdout: Option<String>,
    grader: Option<Arc<dyn Agent>>,
    workdir: Option<PathBuf>,
    change_set: Option<ChangeSet>,
    /// Name of the executing agent when it does not report outcomes.
    outcomes_unsupported: Option<String>,
}

impl std::fmt::Debug for ExecutionExpectation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionExpectation")
            .field("tool_calls", &self.tool_calls)
            .field("stdout", &self.stdout)
            .field("grader", &self.grader.as_ref().map(|g| g.name()))
            .field("workdir", &self.workdir)
            .field("change_set", &self.change_set)
            .finish()
    }
}

impl ExecutionExpectation {
    /// Create a new expectation from execution output.
    pub fn new(output: &ExecutionOutput) -> Self {
        Self {
            tool_calls: output.result.tool_calls.clone(),
            stdout: output.stdout.clone(),
            grader: None,
            workdir: None,
            change_set: None,
            outcomes_unsupported: None,
        }
    }

    /// Create from just tool calls (for backward compatibility / analysis mode).
    pub fn from_tool_calls(tool_calls: &[ToolCall]) -> Self {
        Self {
            tool_calls: tool_calls.to_vec(),
            stdout: None,
            grader: None,
            workdir: None,
            change_set: None,
            outcomes_unsupported: None,
        }
    }

    /// Set the grading agent for stdout review assertions.
    ///
    /// This agent will be used to invoke the LLM for grading stdout content.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let grader = harness.get_agent(AgentType::Claude).unwrap().clone();
    /// expect(&output)
    ///     .with_grader(grader)
    ///     .stdout()
    ///     .review("should confirm success")
    ///     .to_pass();
    /// ```
    pub fn with_grader(mut self, agent: Arc<dyn Agent>) -> Self {
        self.grader = Some(agent);
        self
    }

    /// Set the agent's working directory.
    ///
    /// Path parameters (`file_path`, `notebook_path`, `path`, `pattern`) then
    /// match in either absolute or workdir-relative form, `<workdir>/` is
    /// stripped from other string params (e.g. Bash `command`) as an extra
    /// form, and file assertions resolve relative paths against it.
    pub fn in_workdir(mut self, workdir: impl Into<PathBuf>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }

    /// Set the workspace change set used by `file_changed` / `file_unchanged`.
    pub fn with_change_set(mut self, change_set: ChangeSet) -> Self {
        self.change_set = Some(change_set);
        self
    }

    /// Declare that the calls came from `agent`, which does not report
    /// outcomes (see [`Agent::reports_outcomes`]). Tool assertions using an
    /// outcome filter other than `any` (on the tool or on an ordering
    /// reference) then fail instead of passing on an empty selection.
    pub fn outcomes_unsupported_by(mut self, agent: impl Into<String>) -> Self {
        self.outcomes_unsupported = Some(agent.into());
        self
    }

    /// Create an assertion for a specific tool.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&output)
    ///     .tool(Tool::Read)
    ///     .to_be_called();
    /// ```
    pub fn tool(&self, tool: Tool) -> ToolAssertion {
        self.tools([tool])
    }

    /// Create an assertion matching any of several tools (e.g. `[Edit, Write]`).
    ///
    /// ```rust,ignore
    /// expect(&output).tools([Tool::Edit, Tool::Write]).not_to_be_called();
    /// ```
    pub fn tools<I, S>(&self, tools: I) -> ToolAssertion
    where
        I: IntoIterator<Item = S>,
        S: Into<ToolSel>,
    {
        let mut a = ToolAssertion::new_multi(
            self.tool_calls.clone(),
            tools.into_iter().map(Into::into).collect(),
        );
        a.workdir = self.workdir.clone();
        a.outcomes_unsupported = self.outcomes_unsupported.clone();
        a
    }

    /// Assert some file matching `glob` (relative to the workdir) was added,
    /// modified, or deleted. Needs [`with_change_set`](Self::with_change_set).
    pub fn file_changed(&self, glob: impl Into<String>) -> FileAssertion {
        self.file_assertion(FileCheck::Changed(glob.into()))
    }

    /// Assert no file matching `glob` was added, modified, or deleted.
    pub fn file_unchanged(&self, glob: impl Into<String>) -> FileAssertion {
        self.file_assertion(FileCheck::Unchanged(glob.into()))
    }

    /// Assert a Read / Grep / Glob / NotebookRead call touched a path matching `glob`.
    pub fn file_read(&self, glob: impl Into<String>) -> FileAssertion {
        self.file_assertion(FileCheck::Read(glob.into()))
    }

    /// Assert no Read / Grep / Glob / NotebookRead call touched a path matching `glob`.
    pub fn file_not_read(&self, glob: impl Into<String>) -> FileAssertion {
        self.file_assertion(FileCheck::NotRead(glob.into()))
    }

    /// Assert the file at `path` (relative to the workdir) matches `pattern`
    /// (regex first, then glob, then exact). Needs [`in_workdir`](Self::in_workdir).
    pub fn file_contains(&self, path: impl Into<String>, pattern: impl Into<String>) -> FileAssertion {
        self.file_assertion(FileCheck::Contains {
            path: path.into(),
            pattern: pattern.into(),
        })
    }

    fn file_assertion(&self, check: FileCheck) -> FileAssertion {
        FileAssertion::new(
            check,
            self.tool_calls.clone(),
            self.workdir.clone(),
            self.change_set.clone(),
        )
    }

    /// Create an assertion for stdout content.
    ///
    /// If a grading agent has been set via `.with_grader()`, it will be
    /// automatically passed to the `StdoutAssertion`.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&output)
    ///     .with_grader(agent)
    ///     .stdout()
    ///     .review("should confirm success")
    ///     .to_pass();
    /// ```
    pub fn stdout(&self) -> StdoutAssertion {
        let mut assertion = StdoutAssertion::new(self.stdout.clone());
        if let Some(grader) = &self.grader {
            assertion = assertion.with_grader(grader.clone());
        }
        assertion
    }
}

// =========================================================================
// ToolAssertion
// =========================================================================

/// Builder for assertions on a specific tool (or set of tools).
///
/// Methods like `to_be_called()` evaluate immediately and panic on failure.
/// Use `evaluate()` for non-panicking evaluation.
///
/// Calls are selected by tool, params, outcome and agent scope. Without
/// [`in_agent`](Self::in_agent), negative checks (`not_to_be_called`,
/// `at_most`) count every agent's calls, and positive checks (`to_be_called`,
/// `times`, `at_least`, ordering, `nth_call`) count the main agent's only.
#[derive(Debug, Clone)]
pub struct ToolAssertion {
    tool_calls: Vec<ToolCall>,
    tools: Vec<ToolSel>,
    params: Option<HashMap<String, String>>,
    outcomes: Vec<OutcomeFilter>,
    /// Explicit scope from `in_agent` (None = form-dependent default).
    scope: Option<AgentScope>,
    workdir: Option<PathBuf>,
    expected_count: Option<usize>,
    min_count: Option<usize>,
    max_count: Option<usize>,
    after_ref: Option<OrderRef>,
    before_ref: Option<OrderRef>,
    outcomes_unsupported: Option<String>,
}

impl ToolAssertion {
    /// Create a new tool assertion.
    pub fn new(tool_calls: Vec<ToolCall>, tool: Tool) -> Self {
        Self::new_multi(tool_calls, vec![ToolSel::Known(tool)])
    }

    /// Create an assertion matching any of `tools`.
    pub fn new_multi(tool_calls: Vec<ToolCall>, tools: Vec<ToolSel>) -> Self {
        Self {
            tool_calls,
            tools,
            params: None,
            outcomes: Vec::new(),
            scope: None,
            workdir: None,
            expected_count: None,
            min_count: None,
            max_count: None,
            after_ref: None,
            before_ref: None,
            outcomes_unsupported: None,
        }
    }

    // =========================================================================
    // Builder methods (chainable)
    // =========================================================================

    /// Set parameter expectations for matching.
    ///
    /// Parameters use regex matching. Use `.*` for wildcards, escape special chars with `\`.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use aptitude::params;
    ///
    /// expect(&tool_calls)
    ///     .tool(Tool::Read)
    ///     .with_params(params!{"file_path" => r".*\.txt"})
    ///     .to_be_called();
    /// ```
    pub fn with_params(mut self, params: HashMap<String, String>) -> Self {
        self.params = Some(params);
        self
    }

    /// Only select calls with this outcome. Repeated calls widen the filter
    /// (`.outcome(Success).outcome(Error)` = either). A call with an unknown
    /// outcome only passes [`OutcomeFilter::Any`].
    ///
    /// ```rust,ignore
    /// expect(&output).tool(Tool::Edit).outcome(OutcomeFilter::Denied).not_to_be_called();
    /// ```
    pub fn outcome(mut self, outcome: impl Into<OutcomeFilter>) -> Self {
        self.outcomes.push(outcome.into());
        self
    }

    /// Only select calls with any of these outcomes.
    pub fn outcomes(mut self, outcomes: impl IntoIterator<Item = OutcomeFilter>) -> Self {
        self.outcomes.extend(outcomes);
        self
    }

    /// Select calls from this agent scope. The scope also applies to
    /// ordering references.
    ///
    /// Without it, negative checks (`not_to_be_called`, `at_most`) cover every
    /// agent and positive checks cover the main agent only.
    ///
    /// ```rust,ignore
    /// expect(&output).tool(Tool::Read).in_agent("general-purpose").to_be_called();
    /// expect(&output).tool(Tool::Bash).in_agent("any").not_to_be_called();
    /// ```
    pub fn in_agent(mut self, scope: impl Into<AgentScope>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// Set the workdir for workdir-relative param matching.
    pub fn in_workdir(mut self, workdir: impl Into<PathBuf>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }

    /// Assert the tool was called exactly N times.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&tool_calls)
    ///     .tool(Tool::Read)
    ///     .times(3)
    ///     .to_be_called();
    /// ```
    pub fn times(mut self, n: usize) -> Self {
        self.expected_count = Some(n);
        self
    }

    /// Assert the tool was called at least N times.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&tool_calls)
    ///     .tool(Tool::Read)
    ///     .at_least(2)
    ///     .to_be_called();
    /// ```
    pub fn at_least(mut self, n: usize) -> Self {
        self.min_count = Some(n);
        self
    }

    /// Assert the tool was called at most N times.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&tool_calls)
    ///     .tool(Tool::Read)
    ///     .at_most(5)
    ///     .to_be_called();
    /// ```
    pub fn at_most(mut self, n: usize) -> Self {
        self.max_count = Some(n);
        self
    }

    /// Assert this tool was called after the LAST call of another tool.
    ///
    /// Use [`after_ref`](Self::after_ref) with [`Ref::Any`] for "after any call".
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&tool_calls)
    ///     .tool(Tool::Write)
    ///     .after(Tool::Read)
    ///     .to_be_called();
    /// ```
    pub fn after(self, tool: Tool) -> Self {
        self.after_spec(OrderRef::tool(tool))
    }

    /// Assert this tool was called before the FIRST call of another tool.
    ///
    /// Use [`before_ref`](Self::before_ref) with [`Ref::Any`] for "before any call".
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// expect(&tool_calls)
    ///     .tool(Tool::Read)
    ///     .before(Tool::Write)
    ///     .to_be_called();
    /// ```
    pub fn before(self, tool: Tool) -> Self {
        self.before_spec(OrderRef::tool(tool))
    }

    /// Ordering against a reference with params and an explicit [`Ref`].
    ///
    /// ```rust,ignore
    /// // No Edit after the last test run.
    /// expect(&output)
    ///     .tool(Tool::Edit)
    ///     .after_ref(Tool::Bash, Some(params!{"command" => "cargo test"}), Ref::Last)
    ///     .not_to_be_called();
    /// ```
    pub fn after_ref(
        self,
        tool: impl Into<ToolSel>,
        params: Option<HashMap<String, String>>,
        which: Ref,
    ) -> Self {
        self.after_spec(OrderRef {
            params,
            which: Some(which),
            ..OrderRef::tool(tool)
        })
    }

    /// Like [`after_ref`](Self::after_ref), for `before`.
    pub fn before_ref(
        self,
        tool: impl Into<ToolSel>,
        params: Option<HashMap<String, String>>,
        which: Ref,
    ) -> Self {
        self.before_spec(OrderRef {
            params,
            which: Some(which),
            ..OrderRef::tool(tool)
        })
    }

    /// Set the `after` reference from a full [`OrderRef`].
    pub fn after_spec(mut self, reference: OrderRef) -> Self {
        self.after_ref = Some(reference);
        self
    }

    /// Set the `before` reference from a full [`OrderRef`].
    pub fn before_spec(mut self, reference: OrderRef) -> Self {
        self.before_ref = Some(reference);
        self
    }

    // =========================================================================
    // Assertion methods (panic on failure)
    // =========================================================================

    /// Assert the tool was called.
    ///
    /// Panics with a detailed error message if the assertion fails.
    ///
    /// # Panics
    ///
    /// Panics if the tool was not called (or doesn't match params/ordering).
    pub fn to_be_called(&self) {
        let result = self.evaluate_called(true);
        if !result.passed {
            self.panic_with_context(&result);
        }
    }

    /// Assert the tool was NOT called.
    ///
    /// With an ordering constraint, asserts no matching call in that window:
    /// `.after(R)` = no call after the last R; `.before(R)` = no call before
    /// the first R. If R was never called, this FAILS with "reference never
    /// called" (same as the positive form), rather than passing vacuously.
    ///
    /// # Panics
    ///
    /// Panics if the tool was called (matching any specified params).
    pub fn not_to_be_called(&self) {
        let result = self.evaluate_called(false);
        if !result.passed {
            self.panic_with_context(&result);
        }
    }

    // =========================================================================
    // nth_call pattern
    // =========================================================================

    /// Get the nth call (1-indexed) of this tool for further assertions.
    ///
    /// Calls are selected by tool, outcome and agent scope (not params);
    /// the main agent's only unless [`in_agent`](Self::in_agent) was set.
    ///
    /// # Panics
    ///
    /// Panics if the nth call doesn't exist.
    pub fn nth_call(&self, n: usize) -> NthCallAssertion {
        self.try_nth_call(n).unwrap_or_else(|reason| {
            panic!(
                "assertion failed: expected {} call #{} to exist\n\n  actual: {}\n{}",
                self.label(),
                n,
                reason,
                format_tool_calls(&self.tool_calls)
            )
        })
    }

    /// Get the last call of this tool for further assertions.
    ///
    /// # Panics
    ///
    /// Panics if the tool was never called.
    pub fn last_call(&self) -> NthCallAssertion {
        self.try_last_call().unwrap_or_else(|_| {
            panic!(
                "assertion failed: expected {} to have been called\n\n  actual: 0 calls made\n{}",
                self.label(),
                format_tool_calls(&self.tool_calls)
            )
        })
    }

    /// Non-panicking [`nth_call`](Self::nth_call).
    pub fn try_nth_call(&self, n: usize) -> Result<NthCallAssertion, String> {
        if let Some(reason) = self.unsupported_outcome_reason() {
            return Err(reason);
        }
        let selected = self.selected_calls();
        if n == 0 || n > selected.len() {
            return Err(format!(
                "Tool '{}' call #{} does not exist (only {} calls made)",
                self.label(),
                n,
                selected.len()
            ));
        }
        Ok(self.nth_assertion(selected[n - 1].clone(), n))
    }

    /// Non-panicking [`last_call`](Self::last_call).
    pub fn try_last_call(&self) -> Result<NthCallAssertion, String> {
        if let Some(reason) = self.unsupported_outcome_reason() {
            return Err(reason);
        }
        let selected = self.selected_calls();
        match selected.last() {
            Some(call) => Ok(self.nth_assertion((*call).clone(), selected.len())),
            None => Err(format!("Tool '{}' was never called", self.label())),
        }
    }

    fn nth_assertion(&self, call: ToolCall, n: usize) -> NthCallAssertion {
        NthCallAssertion {
            call,
            label: self.label(),
            n,
            all_calls: self.tool_calls.clone(),
            workdir: self.workdir.clone(),
        }
    }

    // =========================================================================
    // Non-panicking evaluation
    // =========================================================================

    /// Evaluate the assertion without panicking (expects tool to be called).
    pub fn evaluate(&self) -> AssertionResult {
        self.evaluate_called(true)
    }

    /// Evaluate that the tool was NOT called, without panicking.
    pub fn evaluate_not_called(&self) -> AssertionResult {
        self.evaluate_called(false)
    }

    /// A human-readable description, e.g. `Edit|Write not called after the last Bash`.
    pub fn description(&self, should_be_called: bool) -> String {
        self.build_description(should_be_called)
    }

    // =========================================================================
    // Internal helpers
    // =========================================================================

    fn label(&self) -> String {
        tools_label(&self.tools)
    }

    /// The scope for a check: the explicit `in_agent`, or every agent for a
    /// negative check (not called, upper bound) and the main agent otherwise.
    fn scope_for(&self, negative: bool) -> &AgentScope {
        const MAIN: AgentScope = AgentScope::Main;
        const ANY: AgentScope = AgentScope::Any;
        match &self.scope {
            Some(s) => s,
            None if negative => &ANY,
            None => &MAIN,
        }
    }

    fn filter<'a>(&'a self, with_params: bool, scope: &'a AgentScope) -> CallFilter<'a> {
        CallFilter {
            tools: &self.tools,
            params: if with_params { self.params.as_ref() } else { None },
            outcomes: &self.outcomes,
            scope,
            workdir: self.workdir.as_deref(),
        }
    }

    fn ref_filter<'a>(&'a self, r: &'a OrderRef, scope: &'a AgentScope) -> CallFilter<'a> {
        CallFilter {
            tools: &r.tools,
            params: r.params.as_ref(),
            outcomes: &r.outcomes,
            scope,
            workdir: self.workdir.as_deref(),
        }
    }

    /// Calls selected by tool, outcome and scope (ignoring params).
    fn selected_calls(&self) -> Vec<&ToolCall> {
        let f = self.filter(false, self.scope_for(false));
        self.tool_calls.iter().filter(|c| f.matches(c)).collect()
    }

    fn orderings(&self) -> Vec<(Direction, &OrderRef)> {
        let mut v = Vec::new();
        if let Some(r) = &self.after_ref {
            v.push((Direction::After, r));
        }
        if let Some(r) = &self.before_ref {
            v.push((Direction::Before, r));
        }
        v
    }

    /// The failure reason when an outcome filter is used but the executing
    /// agent does not report outcomes.
    fn unsupported_outcome_reason(&self) -> Option<String> {
        let agent = self.outcomes_unsupported.as_ref()?;
        let filtered = |o: &[OutcomeFilter]| o.iter().any(|f| *f != OutcomeFilter::Any);
        let used = filtered(&self.outcomes)
            || self.orderings().iter().any(|(_, r)| filtered(&r.outcomes));
        used.then(|| format!("outcome filters are not supported by the {agent} agent"))
    }

    fn evaluate_called(&self, should_be_called: bool) -> AssertionResult {
        if let Some(reason) = self.unsupported_outcome_reason() {
            return AssertionResult::fail(self.build_description(should_be_called), reason);
        }
        let scope = self.scope_for(!should_be_called);
        let matching = self.filter(true, scope).indices(&self.tool_calls);
        let count = matching.len();
        let label = self.label();

        let mut failures: Vec<String> = Vec::new();

        // Narrow the matching calls to the ordering window (strict
        // comparison by index, so a call is never its own reference).
        let orderings = self.orderings();
        let mut window = matching.clone();
        let mut missing_refs: Vec<String> = Vec::new();
        for (dir, r) in &orderings {
            let refs = self.ref_filter(r, scope).indices(&self.tool_calls);
            let (Some(&first), Some(&last)) = (refs.first(), refs.last()) else {
                missing_refs.push(ref_label(r));
                continue;
            };
            match dir {
                Direction::After => {
                    let threshold = match r.which.unwrap_or(Ref::Last) {
                        Ref::Last => last,
                        Ref::First | Ref::Any => first,
                    };
                    window.retain(|&i| i > threshold);
                }
                Direction::Before => {
                    let threshold = match r.which.unwrap_or(Ref::First) {
                        Ref::First => first,
                        Ref::Last | Ref::Any => last,
                    };
                    window.retain(|&i| i < threshold);
                }
            }
        }

        if should_be_called {
            if count == 0 {
                let param_desc = self
                    .params
                    .as_ref()
                    .map(|p| format!(" with params {}", params_label(p)))
                    .unwrap_or_default();
                failures.push(format!("tool '{}'{} was never called", label, param_desc));
            }
            if let Some(expected) = self.expected_count {
                if count != expected {
                    failures.push(format!("expected {} calls, got {}", expected, count));
                }
            }
            if let Some(min) = self.min_count {
                if count < min {
                    failures.push(format!("expected at least {} calls, got {}", min, count));
                }
            }
            if let Some(max) = self.max_count {
                // An upper bound is a negative constraint: it counts every
                // agent's calls unless in_agent narrows it.
                let upper = self
                    .filter(true, self.scope_for(true))
                    .indices(&self.tool_calls)
                    .len();
                if upper > max {
                    failures.push(format!("expected at most {} calls, got {}", max, upper));
                }
            }
            for r in &missing_refs {
                failures.push(format!("reference never called: '{}'", r));
            }
            if !orderings.is_empty() && missing_refs.is_empty() && count > 0 && window.is_empty() {
                failures.push(format!("'{}' was not called {}", label, self.ordering_desc()));
            }
        } else if orderings.is_empty() {
            if let Some(&i) = matching.first() {
                failures.push(format!(
                    "tool '{}' was called but should not have been. Found (call #{}): {}",
                    label,
                    i + 1,
                    self.tool_calls[i].params
                ));
            }
        } else if !missing_refs.is_empty() {
            // A missing reference fails, as in the positive form: "no X after
            // R" says nothing useful when R never happened, and a vacuous pass
            // would hide that the expected reference step was skipped.
            for r in &missing_refs {
                failures.push(format!("reference never called: '{}'", r));
            }
        } else if let Some(&i) = window.first() {
            failures.push(format!(
                "'{}' was called {} (call #{}): {}",
                label,
                self.ordering_desc(),
                i + 1,
                self.tool_calls[i].params
            ));
        }

        let description = self.build_description(should_be_called);
        if failures.is_empty() {
            AssertionResult::pass(description)
        } else {
            AssertionResult::fail(description, failures.join("; "))
        }
    }

    /// e.g. `after the last 'Read' and before the first 'Bash'`.
    fn ordering_desc(&self) -> String {
        self.orderings()
            .iter()
            .map(|(dir, r)| {
                let (word, default) = match dir {
                    Direction::After => ("after", Ref::Last),
                    Direction::Before => ("before", Ref::First),
                };
                let which = match r.which.unwrap_or(default) {
                    Ref::First => "the first",
                    Ref::Last => "the last",
                    Ref::Any => "any",
                };
                format!("{} {} '{}'", word, which, ref_label(r))
            })
            .collect::<Vec<_>>()
            .join(" and ")
    }

    /// Build a human-readable description of what this assertion checks.
    fn build_description(&self, should_be_called: bool) -> String {
        let mut parts = vec![self.label()];

        if let Some(params) = &self.params {
            parts.push(format!("with {}", params_label(params)));
        }
        if !self.outcomes.is_empty() {
            let o: Vec<&str> = self.outcomes.iter().map(|o| o.as_str()).collect();
            parts.push(format!("[outcome: {}]", o.join("|")));
        }
        match &self.scope {
            None => {}
            Some(AgentScope::Main) => parts.push("[in main agent]".to_string()),
            Some(AgentScope::Any) => parts.push("[in any agent]".to_string()),
            Some(AgentScope::Type(t)) => parts.push(format!("[in agent {}]", t)),
        }

        parts.push(if should_be_called { "called" } else { "not called" }.to_string());

        if !self.orderings().is_empty() {
            parts.push(self.ordering_desc().replace('\'', ""));
        }
        if let Some(n) = self.expected_count {
            parts.push(format!("{} times", n));
        }
        if let Some(n) = self.min_count {
            parts.push(format!("at least {} times", n));
        }
        if let Some(n) = self.max_count {
            if self.scope.is_none() {
                parts.push(format!("at most {} times (all agents)", n));
            } else {
                parts.push(format!("at most {} times", n));
            }
        }

        parts.join(" ")
    }

    fn panic_with_context(&self, result: &AssertionResult) -> ! {
        let reason = result.reason.as_deref().unwrap_or("unknown reason");
        panic!(
            "assertion failed: expected {}\n\n  reason: {}\n{}",
            result.description,
            reason,
            format_tool_calls(&self.tool_calls)
        );
    }
}

fn ref_label(r: &OrderRef) -> String {
    let mut s = tools_label(&r.tools);
    if let Some(p) = &r.params {
        s.push_str(&format!(" with {}", params_label(p)));
    }
    if !r.outcomes.is_empty() {
        let o: Vec<&str> = r.outcomes.iter().map(|o| o.as_str()).collect();
        s.push_str(&format!(" [outcome: {}]", o.join("|")));
    }
    s
}

/// Assertion builder for a specific call (used in nth_call/last_call).
///
/// Provides methods to assert on parameter values for a specific tool call.
#[derive(Debug, Clone)]
pub struct NthCallAssertion {
    call: ToolCall,
    label: String,
    n: usize,
    all_calls: Vec<ToolCall>,
    workdir: Option<PathBuf>,
}

impl NthCallAssertion {
    /// Assert this specific call has the given parameters (panics on mismatch).
    ///
    /// # Panics
    ///
    /// Panics if the parameters don't match.
    pub fn has_params(self, params: HashMap<String, String>) -> Self {
        if !params_match_in(&params, &self.call.params, self.workdir.as_deref()) {
            panic!(
                "assertion failed: {} call #{} params did not match\n\n  expected: {:?}\n  actual: {:?}\n{}",
                self.label, self.n, params, self.call.params, format_tool_calls(&self.all_calls)
            );
        }
        self
    }

    /// Evaluate parameter match without panicking.
    pub fn evaluate_params(&self, params: HashMap<String, String>) -> AssertionResult {
        let description = format!("{} call #{} params match", self.label, self.n);
        if params_match_in(&params, &self.call.params, self.workdir.as_deref()) {
            AssertionResult::pass(description)
        } else {
            AssertionResult::fail(
                description,
                format!("expected {:?}, got {:?}", params, self.call.params),
            )
        }
    }

    /// Get the actual parameters of this call.
    ///
    /// Useful for debugging or custom assertions.
    pub fn params(&self) -> &serde_json::Value {
        &self.call.params
    }

    /// Get the call index (1-indexed).
    pub fn index(&self) -> usize {
        self.n
    }
}

/// Truncate `s` to at most `max` characters (not bytes), replacing the tail
/// with `...` when it is cut. Safe on multi-byte UTF-8.
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}...")
}

/// Format tool calls for inclusion in assertion error messages.
pub(crate) fn format_tool_calls(calls: &[ToolCall]) -> String {
    if calls.is_empty() {
        return "  tool calls made: (none)\n".to_string();
    }

    let mut output = format!("  tool calls made ({}):\n", calls.len());
    for (i, call) in calls.iter().enumerate() {
        let params_preview = call
            .params
            .get("file_path")
            .or_else(|| call.params.get("command"))
            .or_else(|| call.params.get("pattern"))
            .and_then(|v| v.as_str())
            .map(|s| truncate_chars(s, 50))
            .unwrap_or_else(|| "...".to_string());
        output.push_str(&format!(
            "    {}. {} {{ {} }}\n",
            i + 1,
            call.name,
            params_preview
        ));
    }
    output
}
