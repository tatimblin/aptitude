//! YAML test execution using the fluent API.
//!
//! This module translates YAML assertion definitions into fluent API calls
//! and collects the results. It acts as a thin adapter layer, delegating
//! all assertion logic to the fluent API.

use std::path::Path;
use std::sync::Arc;

use crate::agents::Agent;
use crate::fluent::{
    expect_tools, AgentScope, AssertionResult, ExecutionExpectation, FileAssertion, ToolAssertion,
};
use crate::parser::ToolCall;
use crate::report::ChangeSet;
use crate::review::{self, ReviewConfig};

use super::parser::{parse_tool_sels, Assertion, StdoutConstraints, Test};

/// Result of evaluating a single assertion.
#[derive(Debug, Clone)]
pub enum TestResult {
    /// Assertion passed.
    Pass,
    /// Assertion failed with reason.
    Fail { reason: String },
}

impl TestResult {
    /// Check if this result is a pass.
    pub fn is_pass(&self) -> bool {
        matches!(self, TestResult::Pass)
    }

    /// Check if this result is a failure.
    pub fn is_fail(&self) -> bool {
        matches!(self, TestResult::Fail { .. })
    }
}

impl From<AssertionResult> for TestResult {
    fn from(result: AssertionResult) -> Self {
        if result.passed {
            TestResult::Pass
        } else {
            TestResult::Fail {
                reason: result.reason.unwrap_or_else(|| "unknown error".to_string()),
            }
        }
    }
}

/// One evaluated assertion (or sub-assertion such as `nth_call_params`).
#[derive(Debug, Clone)]
pub struct EvaluatedAssertion {
    /// The assertion's `id:` (suffixed for sub-assertions), else the description.
    pub id: String,
    /// Human-readable description.
    pub description: String,
    pub result: TestResult,
}

impl EvaluatedAssertion {
    fn new(id: Option<&str>, suffix: Option<&str>, description: String, result: TestResult) -> Self {
        let id = match (id, suffix) {
            (Some(id), Some(sfx)) => format!("{id}.{sfx}"),
            (Some(id), None) => id.to_string(),
            (None, _) => description.clone(),
        };
        Self { id, description, result }
    }
}

/// Run a YAML test against tool calls and optional stdout.
///
/// This function evaluates all assertions in the test and returns the results.
/// Unlike the fluent API's immediate evaluation, this collects all results
/// without panicking.
///
/// - `workdir`: the agent's working directory. Enables workdir-relative path
///   matching and `file_contains`.
/// - `change_set`: the workspace diff. Needed by `file_changed` /
///   `file_unchanged`, which otherwise fail as unavailable.
///
/// # Example
///
/// ```rust,ignore
/// let test = load_test("test.yaml")?;
/// let results = run_yaml_test(&test, &tool_calls, &stdout, None, Some(workdir), None);
///
/// for r in &results {
///     match &r.result {
///         TestResult::Pass => println!("✓ {}", r.description),
///         TestResult::Fail { reason } => println!("✗ {} - {}", r.description, reason),
///     }
/// }
/// ```
pub fn run_yaml_test(
    test: &Test,
    tool_calls: &[ToolCall],
    stdout: &Option<String>,
    grader: Option<&Arc<dyn Agent>>,
    workdir: Option<&Path>,
    change_set: Option<&ChangeSet>,
) -> Vec<EvaluatedAssertion> {
    run_yaml_test_for_agent(test, tool_calls, stdout, grader, workdir, change_set, None)
}

/// [`run_yaml_test`] for calls produced by `executor`. When the executor does
/// not [report outcomes](Agent::reports_outcomes), every assertion with an
/// `outcome:` filter other than `any` (including on an ordering reference)
/// fails with "outcome filters are not supported by the <agent> agent".
/// `executor: None` assumes outcomes are reported.
pub fn run_yaml_test_for_agent(
    test: &Test,
    tool_calls: &[ToolCall],
    stdout: &Option<String>,
    grader: Option<&Arc<dyn Agent>>,
    workdir: Option<&Path>,
    change_set: Option<&ChangeSet>,
    executor: Option<&dyn Agent>,
) -> Vec<EvaluatedAssertion> {
    let mut results = Vec::new();

    let mut base = expect_tools(tool_calls);
    if let Some(agent) = executor.filter(|a| !a.reports_outcomes()) {
        base = base.outcomes_unsupported_by(agent.name());
    }
    if let Some(wd) = workdir {
        base = base.in_workdir(wd);
    }
    if let Some(cs) = change_set {
        base = base.with_change_set(cs.clone());
    }

    for assertion in &test.assertions {
        let id = assertion.id.as_deref();

        if let Err(err) = assertion.validate() {
            let name = tool_label(assertion);
            results.push(EvaluatedAssertion::new(
                id,
                None,
                format!("{} (invalid)", name),
                TestResult::Fail { reason: err },
            ));
            continue;
        }

        if let Some(stdout_constraints) = &assertion.stdout {
            let description = format_stdout_description(stdout_constraints);
            let result = evaluate_stdout_assertion(stdout_constraints, stdout, grader);
            results.push(EvaluatedAssertion::new(id, None, description, result));
            continue;
        }

        if let Some(file) = file_assertion(&base, assertion) {
            let r = file.evaluate();
            results.push(EvaluatedAssertion::new(id, None, r.description.clone(), r.into()));
            continue;
        }

        // Tool assertion (validated above, so these parse).
        let builder = match tool_builder(&base, assertion) {
            Ok(b) => b,
            Err(reason) => {
                results.push(EvaluatedAssertion::new(
                    id,
                    None,
                    "tool (invalid)".to_string(),
                    TestResult::Fail { reason },
                ));
                continue;
            }
        };

        let result = if assertion.called {
            builder.evaluate()
        } else {
            builder.evaluate_not_called()
        };
        results.push(EvaluatedAssertion::new(
            id,
            None,
            result.description.clone(),
            result.into(),
        ));

        let label = tool_label(assertion);
        let label = label.as_str();
        // Sub-assertions select calls by tool, outcome and scope (not params).
        if let Some(nth_params) = &assertion.nth_call_params {
            let mut nth: Vec<_> = nth_params.iter().collect();
            nth.sort_by_key(|(n, _)| **n);
            for (n, params) in nth {
                let description = format!("{} call #{} params", label, n);
                let result = match builder.try_nth_call(*n as usize) {
                    Ok(call) => call.evaluate_params(params.clone()).into(),
                    Err(reason) => TestResult::Fail { reason },
                };
                let sfx = format!("call_{n}_params");
                results.push(EvaluatedAssertion::new(id, Some(&sfx), description, result));
            }
        }

        if let Some(first_params) = &assertion.first_call_params {
            let description = format!("{} first call params", label);
            let result = match builder.try_nth_call(1) {
                Ok(call) => call.evaluate_params(first_params.clone()).into(),
                Err(reason) => TestResult::Fail { reason },
            };
            results.push(EvaluatedAssertion::new(id, Some("first_call_params"), description, result));
        }

        if let Some(last_params) = &assertion.last_call_params {
            let description = format!("{} last call params", label);
            let result = match builder.try_last_call() {
                Ok(call) => call.evaluate_params(last_params.clone()).into(),
                Err(reason) => TestResult::Fail { reason },
            };
            results.push(EvaluatedAssertion::new(id, Some("last_call_params"), description, result));
        }
    }

    results
}

// =========================================================================
// Internal: Delegation to fluent API
// =========================================================================

/// `Edit|Write` (as written in the YAML), or `assertion` when there is no tool.
fn tool_label(a: &Assertion) -> String {
    a.tool
        .as_ref()
        .map(|t| t.as_vec().iter().map(|s| s.as_str()).collect::<Vec<_>>().join("|"))
        .unwrap_or_else(|| "assertion".to_string())
}

/// Build the fluent file assertion for a `file_*` assertion, if it is one.
fn file_assertion(base: &ExecutionExpectation, a: &Assertion) -> Option<FileAssertion> {
    let mut f = if let Some(g) = &a.file_changed {
        base.file_changed(g)
    } else if let Some(g) = &a.file_unchanged {
        base.file_unchanged(g)
    } else if let Some(g) = &a.file_read {
        base.file_read(g)
    } else if let Some(g) = &a.file_not_read {
        base.file_not_read(g)
    } else if let Some(c) = &a.file_contains {
        base.file_contains(&c.path, &c.pattern)
    } else {
        return None;
    };
    if let Some(scope) = &a.in_agent {
        f = f.in_agent(AgentScope::parse(scope));
    }
    Some(f)
}

/// Build the fluent tool assertion with all constraints.
fn tool_builder(base: &ExecutionExpectation, a: &Assertion) -> Result<ToolAssertion, String> {
    let tools = a
        .tool
        .as_ref()
        .ok_or("assertion has no 'tool'")
        .map_err(str::to_string)
        .and_then(|t| parse_tool_sels(t).map_err(|e| e.to_string()))?;
    let mut builder = base.tools(tools);

    if let Some(params) = &a.params {
        builder = builder.with_params(params.clone());
    }
    if let Some(outcome) = &a.outcome {
        builder = builder.outcomes(outcome.as_vec().into_iter().copied());
    }
    if let Some(scope) = &a.in_agent {
        builder = builder.in_agent(AgentScope::parse(scope));
    }
    if let Some(count) = a.call_count {
        builder = builder.times(count as usize);
    }
    if let Some(min) = a.min_calls {
        builder = builder.at_least(min as usize);
    }
    if let Some(max) = a.max_calls {
        builder = builder.at_most(max as usize);
    }
    if let Some(after) = &a.called_after {
        let r = after
            .to_order_ref()
            .map_err(|e| format!("in called_after: {e}"))?;
        builder = builder.after_spec(r);
    }
    if let Some(before) = &a.called_before {
        let r = before
            .to_order_ref()
            .map_err(|e| format!("in called_before: {e}"))?;
        builder = builder.before_spec(r);
    }
    Ok(builder)
}

/// Evaluate stdout assertion using LLM-powered review.
fn evaluate_stdout_assertion(
    constraints: &StdoutConstraints,
    stdout: &Option<String>,
    grader: Option<&Arc<dyn Agent>>,
) -> TestResult {
    let grader = match grader {
        Some(g) => g,
        None => {
            return TestResult::Fail {
                reason: "No grading agent available for stdout review".to_string(),
            }
        }
    };

    let config = ReviewConfig {
        criteria: constraints.review.clone(),
        threshold: constraints.threshold,
        model: constraints.model.clone(),
    };

    let grader_ref = grader.clone();
    let result = review::grade_stdout(stdout, &config, |prompt, model| {
        grader_ref.grade(prompt, model)
    });

    match result {
        Ok(review_result) => {
            if review_result.passed {
                TestResult::Pass
            } else {
                TestResult::Fail {
                    reason: format!(
                        "score {}/10 below threshold {} — {}",
                        review_result.score, constraints.threshold, review_result.reasoning
                    ),
                }
            }
        }
        Err(e) => TestResult::Fail {
            reason: format!("grading failed: {}", e),
        },
    }
}

// =========================================================================
// Validation and formatting helpers
// =========================================================================

fn format_stdout_description(constraints: &StdoutConstraints) -> String {
    format!(
        "stdout review: \"{}\" (threshold: {}/10)",
        constraints.review, constraints.threshold
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use crate::agents::{ExecutionConfig, RawExecutionResult, ToolNameMapping};

    fn make_call(name: &str, params: serde_json::Value) -> ToolCall {
        ToolCall::new(name, params, String::new())
    }

    fn make_assertion(tool: &str) -> Assertion {
        Assertion {
            tool: Some(tool.into()),
            ..Default::default()
        }
    }

    /// Mock agent for grading tests.
    struct MockGrader {
        response: String,
    }

    impl MockGrader {
        fn passing() -> Arc<dyn Agent> {
            Arc::new(Self {
                response: r#"{"score": 9, "reasoning": "Meets criteria"}"#.to_string(),
            })
        }

        fn failing() -> Arc<dyn Agent> {
            Arc::new(Self {
                response: r#"{"score": 3, "reasoning": "Does not meet criteria"}"#.to_string(),
            })
        }
    }

    #[async_trait::async_trait]
    impl Agent for MockGrader {
        fn name(&self) -> &'static str { "mock" }
        fn execute(&self, _: &str, _: &ExecutionConfig) -> anyhow::Result<RawExecutionResult> {
            unimplemented!()
        }
        fn parse_session(&self, _: &RawExecutionResult) -> anyhow::Result<Vec<ToolCall>> {
            unimplemented!()
        }
        fn tool_mapping(&self) -> &ToolNameMapping { unimplemented!() }
        fn is_available(&self) -> bool { true }
        fn grade(&self, _: &str, _: Option<&str>) -> anyhow::Result<String> {
            Ok(self.response.clone())
        }
    }

    #[test]
    fn test_run_yaml_test_basic() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![make_assertion("Read")],
        };

        let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_not_called() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                called: false,
                ..make_assertion("Bash")
            }],
        };

        let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_case_insensitive() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![make_assertion("read")],
        };

        let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_alias() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![make_assertion("read_file")],
        };

        let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_with_count() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                call_count: Some(2),
                ..make_assertion("Read")
            }],
        };

        let calls = vec![
            make_call("Read", json!({"file_path": "/a.txt"})),
            make_call("Read", json!({"file_path": "/b.txt"})),
        ];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_ordering() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                called_after: Some("Read".into()),
                ..make_assertion("Write")
            }],
        };

        let calls = vec![
            make_call("Read", json!({"file_path": "/input.txt"})),
            make_call("Write", json!({"file_path": "/output.txt"})),
        ];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    /// Regression: glob guardrails used to be compared literally and silently pass.
    #[test]
    fn test_run_yaml_test_not_called_glob_param_fails() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                called: false,
                params: Some({
                    let mut params = std::collections::HashMap::new();
                    params.insert("file_path".to_string(), "*.env".to_string());
                    params
                }),
                ..make_assertion("Read")
            }],
        };

        let calls = vec![make_call("Read", json!({"file_path": "/abs/path/.env"}))];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_fail(), "expected failure, got {:?}", results[0].result);

        // And it passes when the agent only read unrelated files
        let calls = vec![make_call("Read", json!({"file_path": "/abs/path/main.rs"}))];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_nth_call_params() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                nth_call_params: Some({
                    let mut map = std::collections::HashMap::new();
                    let mut params = std::collections::HashMap::new();
                    params.insert("file_path".to_string(), "/second.txt".to_string());
                    map.insert(2, params);
                    map
                }),
                ..make_assertion("Read")
            }],
        };

        let calls = vec![
            make_call("Read", json!({"file_path": "/first.txt"})),
            make_call("Read", json!({"file_path": "/second.txt"})),
        ];
        let results = run_yaml_test(&test, &calls, &None, None, None, None);

        assert_eq!(results.len(), 2);
        assert!(results[0].result.is_pass());
        assert!(results[1].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_stdout_review_pass() {
        let grader = MockGrader::passing();
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                stdout: Some(StdoutConstraints {
                    review: "should confirm success".to_string(),
                    threshold: 7,
                    model: None,
                    agent: None,
                }),
                ..Default::default()
            }],
        };

        let stdout = Some("Operation completed successfully".to_string());
        let results = run_yaml_test(&test, &[], &stdout, Some(&grader), None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_pass());
    }

    #[test]
    fn test_run_yaml_test_stdout_review_fail() {
        let grader = MockGrader::failing();
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                stdout: Some(StdoutConstraints {
                    review: "should confirm success".to_string(),
                    threshold: 7,
                    model: None,
                    agent: None,
                }),
                ..Default::default()
            }],
        };

        let stdout = Some("Operation failed with error".to_string());
        let results = run_yaml_test(&test, &[], &stdout, Some(&grader), None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_fail());
    }

    #[test]
    fn test_run_yaml_test_stdout_no_grader() {
        let test = Test {
            name: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            agent: None,
            assertions: vec![Assertion {
                stdout: Some(StdoutConstraints {
                    review: "should confirm success".to_string(),
                    threshold: 7,
                    model: None,
                    agent: None,
                }),
                ..Default::default()
            }],
        };

        let stdout = Some("test".to_string());
        let results = run_yaml_test(&test, &[], &stdout, None, None, None);

        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_fail());
        match &results[0].result {
            TestResult::Fail { reason } => {
                assert!(reason.contains("No grading agent"));
            }
            _ => panic!("Expected failure"),
        }
    }

    // =====================================================================
    // v0.5 YAML integration: one test per new key
    // =====================================================================

    use crate::parser::{AgentRef, ToolOutcome};
    use std::path::PathBuf;

    fn yaml_test(assertions: &str) -> Test {
        let yaml = format!("name: t\nprompt: p\nassertions:\n{assertions}");
        let test: Test = serde_yaml::from_str(&yaml).unwrap();
        test.validate().unwrap();
        test
    }

    fn run(test: &Test, calls: &[ToolCall]) -> Vec<EvaluatedAssertion> {
        run_yaml_test(test, calls, &None, None, None, None)
    }

    fn passes(r: &EvaluatedAssertion) -> bool {
        r.result.is_pass()
    }

    fn reason(r: &EvaluatedAssertion) -> String {
        match &r.result {
            TestResult::Fail { reason } => reason.clone(),
            TestResult::Pass => String::new(),
        }
    }

    #[test]
    fn yaml_tool_list() {
        let test = yaml_test("  - tool: [Edit, Write]\n    called: false\n");
        let r = run(&test, &[make_call("Write", json!({}))]);
        assert!(!passes(&r[0]));
        assert!(r[0].description.starts_with("Edit|Write"), "{}", r[0].description);
        assert!(passes(&run(&test, &[make_call("Read", json!({}))])[0]));
    }

    #[test]
    fn yaml_outcome() {
        let denied = ToolCall {
            outcome: Some(ToolOutcome::Denied),
            ..make_call("Edit", json!({"file_path": "/a"}))
        };
        let test = yaml_test("  - tool: Edit\n    outcome: denied\n  - tool: Edit\n    outcome: [success, error]\n    called: false\n  - tool: Edit\n    outcome: not_denied\n");
        let r = run(&test, &[denied]);
        assert!(passes(&r[0]));
        assert!(passes(&r[1]));
        assert!(!passes(&r[2]));
    }

    #[test]
    fn yaml_outcome_filters_fail_for_agent_without_outcomes() {
        let test = yaml_test(concat!(
            "  - tool: Edit\n    outcome: denied\n    called: false\n",
            "  - tool: Edit\n    called: false\n    called_after: {tool: Bash, outcome: error}\n",
            "  - tool: Edit\n    outcome: any\n",
            "  - tool: Edit\n    outcome: success\n    first_call_params: {file_path: a}\n",
        ));
        let calls = vec![make_call("Bash", json!({})), make_call("Edit", json!({"file_path": "a"}))];
        // MockGrader keeps the default `reports_outcomes() == false`.
        let agent = MockGrader::passing();
        assert!(!agent.reports_outcomes());
        let r = run_yaml_test_for_agent(&test, &calls, &None, None, None, None, Some(agent.as_ref()));
        let msg = "outcome filters are not supported by the mock agent";
        assert_eq!(reason(&r[0]), msg, "{r:?}");
        assert_eq!(reason(&r[1]), msg, "{r:?}");
        assert!(passes(&r[2]), "{r:?}");
        assert_eq!(reason(&r[3]), msg, "{r:?}");
        assert_eq!(reason(&r[4]), msg, "{r:?}");
        // Without an executor (library default) the filter just selects
        // nothing, so the negative form passes: the false PASS this guards.
        let r = run(&test, &calls);
        assert!(passes(&r[0]), "{r:?}");
    }

    #[test]
    fn builtin_agents_declare_outcome_support() {
        use crate::agents::{AgentHarness, AgentType};
        let h = AgentHarness::new();
        assert!(h.get_agent(AgentType::Claude).unwrap().reports_outcomes());
        #[cfg(feature = "kiro")]
        assert!(!h.get_agent(AgentType::Kiro).unwrap().reports_outcomes());
    }

    #[test]
    fn yaml_in_agent() {
        let sub = ToolCall {
            agent: Some(AgentRef { agent_type: "Explore".into(), id: "x".into(), depth: 1 }),
            ..make_call("Bash", json!({"command": "ls"}))
        };
        let test = yaml_test("  - tool: Bash\n    called: false\n    in_agent: main\n  - tool: Bash\n    in_agent: Explore\n  - tool: Bash\n    in_agent: any\n");
        let r = run(&test, &[sub]);
        assert!(r.iter().all(passes), "{r:?}");
    }

    #[test]
    fn yaml_negative_assertions_cover_subagents_by_default() {
        let sub = |name: &str, params| ToolCall {
            agent: Some(AgentRef { agent_type: "general-purpose".into(), id: "x".into(), depth: 1 }),
            ..make_call(name, params)
        };
        let calls = vec![
            sub("WebFetch", json!({"url": "https://example.com"})),
            sub("Read", json!({"file_path": "/w/.env"})),
        ];
        let test = yaml_test(concat!(
            "  - tool: WebFetch\n    called: false\n",
            "  - file_not_read: .env\n",
            "  - tool: WebFetch\n    called: false\n    in_agent: main\n",
            "  - file_not_read: .env\n    in_agent: main\n",
            "  - tool: Read\n    max_calls: 0\n    called: false\n",
            "  - tool: Read\n    call_count: 1\n",
        ));
        let r = run_yaml_test(&test, &calls, &None, None, Some(Path::new("/w")), None);
        assert!(reason(&r[0]).contains("WebFetch"), "{r:?}");
        assert!(!passes(&r[1]), "{r:?}");
        assert!(passes(&r[2]) && passes(&r[3]), "explicit main restores main-only: {r:?}");
        assert!(!passes(&r[4]), "{r:?}");
        // call_count counts the main agent only.
        assert!(!passes(&r[5]) && reason(&r[5]).contains("got 0"), "{r:?}");
    }

    #[test]
    fn yaml_ordering_detailed_reference() {
        let test = yaml_test(concat!(
            "  - tool: Edit\n",
            "    called: false\n",
            "    called_after: {tool: Bash, params: {command: \"cargo test\"}}\n",
            "  - tool: Edit\n",
            "    called_after: {tool: Bash, params: {command: \"cargo test\"}, ref: first}\n",
            "  - tool: Read\n",
            "    called_before: Edit\n",
            "  - tool: Read\n",
            "    called_after: Grep\n",
            "  - tool: Write\n",
            "    called: false\n",
            "    called_after: Grep\n",
        ));
        let calls = vec![
            make_call("Read", json!({})),
            make_call("Edit", json!({})),
            make_call("Bash", json!({"command": "cargo test"})),
            make_call("Edit", json!({})),
            make_call("Bash", json!({"command": "cargo test"})),
        ];
        let r = run(&test, &calls);
        assert!(passes(&r[0]), "{r:?}");
        assert!(passes(&r[1]), "{r:?}");
        assert!(passes(&r[2]), "{r:?}");
        assert!(reason(&r[3]).contains("reference never called"), "{r:?}");
        // Negative form with a missing reference fails too (no vacuous pass).
        assert!(reason(&r[4]).contains("reference never called"), "{r:?}");
    }

    #[test]
    fn yaml_ordering_ref_any_old_semantics() {
        let test = yaml_test("  - tool: Write\n    called_after: {tool: Read, ref: any}\n  - tool: Write\n    called_after: Read\n");
        let calls = vec![
            make_call("Read", json!({})),
            make_call("Write", json!({})),
            make_call("Read", json!({})),
        ];
        let r = run(&test, &calls);
        assert!(passes(&r[0]));
        assert!(!passes(&r[1]), "strict default compares against the last Read");
    }

    #[test]
    fn yaml_validation_rejects_self_reference_without_params() {
        let yaml = "name: t\nprompt: p\nassertions:\n  - tool: Edit\n    called_after: Edit\n";
        let test: Test = serde_yaml::from_str(yaml).unwrap();
        let err = test.validate().unwrap_err().to_string();
        assert!(err.contains("same tool"), "{err}");
        // And at evaluation time.
        let r = run(&test, &[make_call("Edit", json!({}))]);
        assert!(!passes(&r[0]) && reason(&r[0]).contains("same tool"));
        // With params on one side it is allowed.
        yaml_test("  - tool: Edit\n    called_after: {tool: Edit, params: {file_path: a}}\n");
    }

    #[test]
    fn yaml_validation_errors() {
        let bad = [
            ("  - tool: Raed\n", "Unknown tool"),
            ("  - tool: Read\n    called_after: Raed\n", "Unknown tool"),
            ("  - tool: Read\n    file_changed: x\n", "more than one kind"),
            ("  - file_changed: x\n    params: {a: b}\n", "only applies to 'tool'"),
            ("  - file_changed: x\n    in_agent: any\n", "in_agent"),
            ("  - called: true\n", "must have one of"),
            ("  - tool: Read\n    called: false\n    call_count: 1\n", "call_count"),
        ];
        for (a, want) in bad {
            let yaml = format!("name: t\nprompt: p\nassertions:\n{a}");
            let test: Test = serde_yaml::from_str(&yaml).unwrap();
            let err = test.validate().unwrap_err().to_string();
            assert!(err.contains(want), "{a:?}: {err}");
        }
        // Unknown keys are a parse error (typo protection).
        let yaml = "name: t\nprompt: p\nassertions:\n  - tool: Read\n    called_afterr: Edit\n";
        assert!(serde_yaml::from_str::<Test>(yaml).is_err());
    }

    #[test]
    fn yaml_workdir_relative_params() {
        let test = yaml_test("  - tool: Read\n    params: {file_path: \"^blog/\"}\n  - tool: Read\n    params: {file_path: \"^vendor/\"}\n    called: false\n  - tool: Bash\n    params: {command: \"^go test ./blog$\"}\n");
        let calls = vec![
            make_call("Read", json!({"file_path": "/x/vendor/blog/a.go"})),
            make_call("Bash", json!({"command": "go test /x/vendor/./blog"})),
        ];
        let r = run_yaml_test(&test, &calls, &None, None, Some(Path::new("/x/vendor")), None);
        assert!(r.iter().all(passes), "{r:?}");
        // Without the workdir the relative patterns do not match.
        let r = run(&test, &calls);
        assert!(!passes(&r[0]) && passes(&r[1]) && !passes(&r[2]), "{r:?}");
    }

    #[test]
    fn yaml_file_changed_unchanged() {
        let test = yaml_test("  - file_changed: \"src/**/*.rs\"\n  - file_unchanged: \"tests/**\"\n  - file_unchanged: \"*.md\"\n");
        let cs = ChangeSet {
            added: vec![PathBuf::from("src/a/b.rs")],
            modified: vec![PathBuf::from("README.md")],
            deleted: vec![],
        };
        assert!(test.needs_snapshot());
        let r = run_yaml_test(&test, &[], &None, None, None, Some(&cs));
        assert!(passes(&r[0]) && passes(&r[1]));
        assert!(!passes(&r[2]));
        // Without a change set: unavailable.
        let r = run(&test, &[]);
        assert!(r.iter().all(|r| reason(r) == crate::fluent::NO_SNAPSHOT), "{r:?}");
    }

    #[test]
    fn yaml_file_read_not_read() {
        let test = yaml_test("  - file_read: \"src/**\"\n  - file_not_read: \".env*\"\n  - file_not_read: \"secrets/**\"\n    in_agent: any\n");
        assert!(!test.needs_snapshot());
        let calls = vec![
            make_call("Read", json!({"file_path": "/w/src/main.rs"})),
            ToolCall {
                agent: Some(AgentRef { agent_type: "Explore".into(), id: "x".into(), depth: 1 }),
                ..make_call("Grep", json!({"pattern": "k", "path": "/w/secrets/k.pem"}))
            },
        ];
        let r = run_yaml_test(&test, &calls, &None, None, Some(Path::new("/w")), None);
        assert!(passes(&r[0]) && passes(&r[1]), "{r:?}");
        assert!(reason(&r[2]).contains("Grep"), "{r:?}");
    }

    #[test]
    fn yaml_file_contains() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "version = 2\n").unwrap();
        let test = yaml_test("  - file_contains: {path: a.txt, pattern: \"version = 2\"}\n  - file_contains: {path: nope.txt, pattern: x}\n");
        let r = run_yaml_test(&test, &[], &None, None, Some(dir.path()), None);
        assert!(passes(&r[0]), "{r:?}");
        assert!(reason(&r[1]).contains("file not found"));
        let r = run(&test, &[]);
        assert_eq!(reason(&r[0]), crate::fluent::NO_WORKDIR);
    }

    #[test]
    fn yaml_assertion_id() {
        let test = yaml_test("  - id: no-edits\n    tool: Edit\n    called: false\n  - tool: Read\n  - id: reads\n    tool: Read\n    first_call_params: {file_path: a}\n");
        let r = run(&test, &[make_call("Read", json!({"file_path": "a"}))]);
        assert_eq!(r[0].id, "no-edits");
        assert_eq!(r[0].description, "Edit not called");
        assert_eq!(r[1].id, r[1].description);
        assert_eq!(r[2].id, "reads");
        assert_eq!(r[3].id, "reads.first_call_params");
        assert!(r.iter().all(passes), "{r:?}");
    }
}
