//! Tests for the fluent assertion API.

use super::*;
use crate::params;
use crate::parser::ToolCall;
use serde_json::json;

fn make_call(name: &str, params: serde_json::Value) -> ToolCall {
    ToolCall::new(name, params, String::new())
}

#[test]
fn test_expect_tool_called() {
    let calls = vec![make_call("Read", json!({"file_path": "/tmp/test.txt"}))];

    // Should not panic
    expect_tools(&calls).tool(Tool::Read).to_be_called();
}

#[test]
fn test_expect_tool_not_called() {
    let calls = vec![make_call("Read", json!({"file_path": "/tmp/test.txt"}))];

    // Should not panic
    expect_tools(&calls).tool(Tool::Bash).not_to_be_called();
}

#[test]
#[should_panic(expected = "assertion failed")]
fn test_expect_tool_called_fails() {
    let calls = vec![make_call("Read", json!({"file_path": "/tmp/test.txt"}))];

    // Should panic - Bash was never called
    expect_tools(&calls).tool(Tool::Bash).to_be_called();
}

#[test]
#[should_panic(expected = "assertion failed")]
fn test_expect_tool_not_called_fails() {
    let calls = vec![make_call("Read", json!({"file_path": "/tmp/test.txt"}))];

    // Should panic - Read was called
    expect_tools(&calls).tool(Tool::Read).not_to_be_called();
}

#[test]
fn test_with_params_regex() {
    let calls = vec![make_call("Read", json!({"file_path": "/tmp/test.txt"}))];

    expect_tools(&calls)
        .tool(Tool::Read)
        .with_params(params! {"file_path" => r".*\.txt"})
        .to_be_called();
}

#[test]
fn test_with_params_no_match() {
    let calls = vec![make_call("Read", json!({"file_path": "/tmp/test.txt"}))];

    // Read was called but not with .rs files
    expect_tools(&calls)
        .tool(Tool::Read)
        .with_params(params! {"file_path" => r".*\.rs"})
        .not_to_be_called();
}

#[test]
fn test_times_exact() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Read", json!({"file_path": "/b.txt"})),
    ];

    expect_tools(&calls).tool(Tool::Read).times(2).to_be_called();
}

#[test]
#[should_panic(expected = "expected 3 calls, got 2")]
fn test_times_wrong_count() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Read", json!({"file_path": "/b.txt"})),
    ];

    expect_tools(&calls).tool(Tool::Read).times(3).to_be_called();
}

#[test]
fn test_at_least() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Read", json!({"file_path": "/b.txt"})),
        make_call("Read", json!({"file_path": "/c.txt"})),
    ];

    expect_tools(&calls).tool(Tool::Read).at_least(2).to_be_called();
    expect_tools(&calls).tool(Tool::Read).at_least(3).to_be_called();
}

#[test]
#[should_panic(expected = "expected at least 3 calls, got 2")]
fn test_at_least_fails() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Read", json!({"file_path": "/b.txt"})),
    ];

    expect_tools(&calls).tool(Tool::Read).at_least(3).to_be_called();
}

#[test]
fn test_at_most() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Read", json!({"file_path": "/b.txt"})),
    ];

    expect_tools(&calls).tool(Tool::Read).at_most(2).to_be_called();
    expect_tools(&calls).tool(Tool::Read).at_most(5).to_be_called();
}

#[test]
#[should_panic(expected = "expected at most 2 calls, got 3")]
fn test_at_most_fails() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Read", json!({"file_path": "/b.txt"})),
        make_call("Read", json!({"file_path": "/c.txt"})),
    ];

    expect_tools(&calls).tool(Tool::Read).at_most(2).to_be_called();
}

#[test]
fn test_after() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/input.txt"})),
        make_call("Write", json!({"file_path": "/output.txt"})),
    ];

    expect_tools(&calls)
        .tool(Tool::Write)
        .after(Tool::Read)
        .to_be_called();
}

#[test]
#[should_panic(expected = "was not called after")]
fn test_after_wrong_order() {
    let calls = vec![
        make_call("Write", json!({"file_path": "/output.txt"})),
        make_call("Read", json!({"file_path": "/input.txt"})),
    ];

    expect_tools(&calls)
        .tool(Tool::Write)
        .after(Tool::Read)
        .to_be_called();
}

#[test]
fn test_before() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/input.txt"})),
        make_call("Write", json!({"file_path": "/output.txt"})),
    ];

    expect_tools(&calls)
        .tool(Tool::Read)
        .before(Tool::Write)
        .to_be_called();
}

#[test]
#[should_panic(expected = "was not called before")]
fn test_before_wrong_order() {
    let calls = vec![
        make_call("Write", json!({"file_path": "/output.txt"})),
        make_call("Read", json!({"file_path": "/input.txt"})),
    ];

    expect_tools(&calls)
        .tool(Tool::Read)
        .before(Tool::Write)
        .to_be_called();
}

#[test]
fn test_nth_call() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/first.txt"})),
        make_call("Read", json!({"file_path": "/second.txt"})),
        make_call("Read", json!({"file_path": "/third.txt"})),
    ];

    // New builder-based API
    expect_tools(&calls)
        .tool(Tool::Read)
        .nth_call(1)
        .has_params(params! {"file_path" => "/first.txt"});

    expect_tools(&calls)
        .tool(Tool::Read)
        .nth_call(2)
        .has_params(params! {"file_path" => "/second.txt"});

    expect_tools(&calls)
        .tool(Tool::Read)
        .nth_call(3)
        .has_params(params! {"file_path" => "/third.txt"});
}

#[test]
#[should_panic(expected = "call #4 to exist")]
fn test_nth_call_out_of_bounds() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/first.txt"})),
        make_call("Read", json!({"file_path": "/second.txt"})),
    ];

    // Will panic when trying to get call #4
    let _ = expect_tools(&calls).tool(Tool::Read).nth_call(4);
}

#[test]
#[should_panic(expected = "params did not match")]
fn test_nth_call_wrong_params() {
    let calls = vec![make_call("Read", json!({"file_path": "/first.txt"}))];

    expect_tools(&calls)
        .tool(Tool::Read)
        .nth_call(1)
        .has_params(params! {"file_path" => "/wrong.txt"});
}

#[test]
fn test_last_call() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/first.txt"})),
        make_call("Read", json!({"file_path": "/second.txt"})),
        make_call("Read", json!({"file_path": "/last.txt"})),
    ];

    expect_tools(&calls)
        .tool(Tool::Read)
        .last_call()
        .has_params(params! {"file_path" => "/last.txt"});
}

#[test]
fn test_nth_call_evaluate_params() {
    let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];

    // Non-panicking evaluation
    let result = expect_tools(&calls)
        .tool(Tool::Read)
        .nth_call(1)
        .evaluate_params(params! {"file_path" => r".*\.txt"});
    assert!(result.passed);

    let result = expect_tools(&calls)
        .tool(Tool::Read)
        .nth_call(1)
        .evaluate_params(params! {"file_path" => r".*\.rs"});
    assert!(!result.passed);
}

#[test]
fn test_evaluate_non_panicking() {
    let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];

    let result = expect_tools(&calls).tool(Tool::Read).evaluate();
    assert!(result.passed);
    assert!(result.reason.is_none());

    let result = expect_tools(&calls).tool(Tool::Bash).evaluate();
    assert!(!result.passed);
    assert!(result.reason.is_some());
}

#[test]
fn test_empty_tool_calls() {
    let calls: Vec<ToolCall> = vec![];

    expect_tools(&calls).tool(Tool::Read).not_to_be_called();
    expect_tools(&calls).tool(Tool::Bash).not_to_be_called();
}

#[test]
fn test_multiple_assertions_same_tool() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/config.json"})),
        make_call("Read", json!({"file_path": "/settings.yaml"})),
    ];

    expect_tools(&calls).tool(Tool::Read).to_be_called();
    expect_tools(&calls).tool(Tool::Read).at_least(2).to_be_called();
    expect_tools(&calls)
        .tool(Tool::Read)
        .with_params(params! {"file_path" => r".*\.json"})
        .to_be_called();
    expect_tools(&calls)
        .tool(Tool::Read)
        .with_params(params! {"file_path" => r".*\.yaml"})
        .to_be_called();
}

#[test]
fn test_chained_constraints() {
    let calls = vec![
        make_call("Glob", json!({"pattern": "**/*.rs"})),
        make_call("Read", json!({"file_path": "/src/main.rs"})),
        make_call("Read", json!({"file_path": "/src/lib.rs"})),
        make_call("Write", json!({"file_path": "/output.txt"})),
    ];

    // Read was called at least twice, after Glob, and before Write
    expect_tools(&calls)
        .tool(Tool::Read)
        .at_least(2)
        .after(Tool::Glob)
        .to_be_called();
}

#[test]
fn test_evaluate_not_called() {
    let calls = vec![make_call("Read", json!({"file_path": "/test.txt"}))];

    // Bash was not called - should pass
    let result = expect_tools(&calls).tool(Tool::Bash).evaluate_not_called();
    assert!(result.passed);

    // Read was called - should fail
    let result = expect_tools(&calls).tool(Tool::Read).evaluate_not_called();
    assert!(!result.passed);
}

#[test]
fn test_all_constraints_checked() {
    // Test that ALL constraints are checked, not just the first one
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
        make_call("Glob", json!({"pattern": "**/*"})),
    ];

    // Read was called once but AFTER Glob (wrong order)
    // Both count (times(2)) and ordering (after Glob) should fail
    let result = expect_tools(&calls)
        .tool(Tool::Read)
        .times(2)
        .after(Tool::Glob)
        .evaluate();

    assert!(!result.passed);
    // Should contain both failures
    let reason = result.reason.unwrap();
    assert!(reason.contains("expected 2 calls"), "Should mention count failure: {}", reason);
    assert!(reason.contains("was not called after"), "Should mention ordering failure: {}", reason);
}

#[test]
fn test_multiple_count_constraints() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/a.txt"})),
    ];

    // Check that min and max constraints work together
    let result = expect_tools(&calls)
        .tool(Tool::Read)
        .at_least(1)
        .at_most(5)
        .evaluate();
    assert!(result.passed);

    // Should fail when count is outside range
    let result = expect_tools(&calls)
        .tool(Tool::Read)
        .at_least(3)
        .evaluate();
    assert!(!result.passed);
}

// =========================================================================
// v0.5: strict ordering, selection, paths, file assertions
// =========================================================================

use crate::parser::{AgentRef, ToolOutcome};
use crate::report::ChangeSet;
use std::path::PathBuf;

fn call_with(name: &str, params: serde_json::Value, outcome: Option<ToolOutcome>) -> ToolCall {
    ToolCall {
        outcome,
        ..make_call(name, params)
    }
}

fn sub_call(name: &str, params: serde_json::Value, agent_type: &str) -> ToolCall {
    ToolCall {
        agent: Some(AgentRef {
            agent_type: agent_type.to_string(),
            id: "a1".to_string(),
            depth: 1,
        }),
        ..make_call(name, params)
    }
}

/// Edit, Bash(test), Edit, Bash(test)
fn edit_test_sequence() -> Vec<ToolCall> {
    vec![
        make_call("Read", json!({"file_path": "/a"})),
        make_call("Edit", json!({"file_path": "/a"})),
        make_call("Bash", json!({"command": "cargo test"})),
        make_call("Edit", json!({"file_path": "/b"})),
        make_call("Bash", json!({"command": "cargo test"})),
    ]
}

#[test]
fn test_after_defaults_to_last_reference() {
    let calls = vec![
        make_call("Read", json!({})),
        make_call("Write", json!({})),
        make_call("Read", json!({})),
    ];
    // Write is after the first Read but not after the last.
    let r = expect_tools(&calls).tool(Tool::Write).after(Tool::Read).evaluate();
    assert!(!r.passed, "{:?}", r);
    assert!(r.reason.unwrap().contains("was not called after the last 'Read'"));
    // ref: first and ref: any accept it.
    for which in [Ref::First, Ref::Any] {
        let r = expect_tools(&calls)
            .tool(Tool::Write)
            .after_ref(Tool::Read, None, which)
            .evaluate();
        assert!(r.passed, "{which:?}: {:?}", r);
    }
}

#[test]
fn test_before_defaults_to_first_reference() {
    let calls = vec![
        make_call("Write", json!({})),
        make_call("Read", json!({})),
        make_call("Write", json!({})),
    ];
    // Read is before the last Write but not before the first.
    let r = expect_tools(&calls).tool(Tool::Read).before(Tool::Write).evaluate();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("was not called before the first 'Write'"));
    for which in [Ref::Last, Ref::Any] {
        let r = expect_tools(&calls)
            .tool(Tool::Read)
            .before_ref(Tool::Write, None, which)
            .evaluate();
        assert!(r.passed, "{which:?}: {:?}", r);
    }
}

#[test]
fn test_ref_any_keeps_old_loose_semantics() {
    // Old semantics: after ANY Read / before ANY Write.
    let calls = vec![
        make_call("Read", json!({})),
        make_call("Write", json!({})),
        make_call("Read", json!({})),
        make_call("Write", json!({})),
    ];
    let e = expect_tools(&calls);
    assert!(e.tool(Tool::Write).after_ref(Tool::Read, None, Ref::Any).evaluate().passed);
    assert!(e.tool(Tool::Read).before_ref(Tool::Write, None, Ref::Any).evaluate().passed);
    // Still fails when there is no such pair at all.
    let calls = vec![make_call("Write", json!({})), make_call("Read", json!({}))];
    assert!(!expect_tools(&calls)
        .tool(Tool::Write)
        .after_ref(Tool::Read, None, Ref::Any)
        .evaluate()
        .passed);
}

#[test]
fn test_reference_with_params() {
    let calls = edit_test_sequence();
    // An Edit after the LAST test run? No.
    let r = expect_tools(&calls)
        .tool(Tool::Edit)
        .after_ref(Tool::Bash, Some(params! {"command" => "cargo test"}), Ref::Last)
        .evaluate();
    assert!(!r.passed);
    // ...but there is one after the first.
    assert!(expect_tools(&calls)
        .tool(Tool::Edit)
        .after_ref(Tool::Bash, Some(params! {"command" => "cargo test"}), Ref::First)
        .evaluate()
        .passed);
    // Read before the first Edit of /b.
    assert!(expect_tools(&calls)
        .tool(Tool::Read)
        .before_ref(Tool::Edit, Some(params! {"file_path" => "/b"}), Ref::First)
        .evaluate()
        .passed);
}

#[test]
fn test_self_reference_is_excluded() {
    let calls = vec![make_call("Edit", json!({"file_path": "/a"}))];
    let r = expect_tools(&calls).tool(Tool::Edit).after(Tool::Edit).evaluate();
    assert!(!r.passed, "a call must not be its own reference");
    let r = expect_tools(&calls).tool(Tool::Edit).before(Tool::Edit).evaluate();
    assert!(!r.passed);

    // Two Edits: the second is after the first (with ref: first).
    let calls = vec![
        make_call("Edit", json!({"file_path": "/a"})),
        make_call("Edit", json!({"file_path": "/b"})),
    ];
    assert!(expect_tools(&calls)
        .tool(Tool::Edit)
        .with_params(params! {"file_path" => "/b"})
        .after_ref(Tool::Edit, Some(params! {"file_path" => "/a"}), Ref::Last)
        .evaluate()
        .passed);
}

#[test]
fn test_outcome_filters_fail_when_agent_reports_no_outcomes() {
    // Kiro-like calls: no outcome recorded.
    let calls = vec![make_call("Edit", json!({})), make_call("Bash", json!({}))];
    let e = expect_tools(&calls).outcomes_unsupported_by("kiro");
    let msg = "outcome filters are not supported by the kiro agent";

    // Without the flag, `called: false` + `outcome: denied` passes vacuously.
    let vacuous = expect_tools(&calls).tool(Tool::Edit).outcome(OutcomeFilter::Denied);
    assert!(vacuous.evaluate_not_called().passed);

    for r in [
        e.tool(Tool::Edit).outcome(OutcomeFilter::Denied).evaluate_not_called(),
        e.tool(Tool::Edit).outcome(OutcomeFilter::Success).evaluate(),
        e.tool(Tool::Edit)
            .after_spec(OrderRef {
                outcomes: vec![OutcomeFilter::Error],
                ..OrderRef::tool(Tool::Bash)
            })
            .evaluate_not_called(),
    ] {
        assert!(!r.passed);
        assert_eq!(r.reason.as_deref(), Some(msg));
    }
    let r = e.tool(Tool::Edit).outcome(OutcomeFilter::NotDenied).try_nth_call(1);
    assert_eq!(r.err().as_deref(), Some(msg));
    // `any` and no filter are fine.
    assert!(e.tool(Tool::Edit).outcome(OutcomeFilter::Any).evaluate().passed);
    assert!(e.tool(Tool::Edit).evaluate().passed);
}

#[test]
fn test_missing_reference_fails() {
    let calls = vec![make_call("Write", json!({}))];
    let r = expect_tools(&calls).tool(Tool::Write).after(Tool::Read).evaluate();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("reference never called: 'Read'"));
    let r = expect_tools(&calls).tool(Tool::Write).before(Tool::Read).evaluate();
    assert!(r.reason.unwrap().contains("reference never called"));
}

#[test]
fn test_not_called_after_last_reference() {
    let calls = edit_test_sequence();
    let test_run = || Some(params! {"command" => "cargo test"});
    // Negative: no Edit after the last test run -> passes.
    assert!(expect_tools(&calls)
        .tool(Tool::Edit)
        .after_ref(Tool::Bash, test_run(), Ref::Last)
        .evaluate_not_called()
        .passed);

    // Positive violation: an Edit after the last test run -> fails.
    let mut calls2 = calls.clone();
    calls2.push(make_call("Edit", json!({"file_path": "/c"})));
    let r = expect_tools(&calls2)
        .tool(Tool::Edit)
        .after_ref(Tool::Bash, test_run(), Ref::Last)
        .evaluate_not_called();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("call #6"));

    // Reference never called -> fails (no vacuous pass).
    let calls3 = vec![make_call("Edit", json!({}))];
    let r = expect_tools(&calls3)
        .tool(Tool::Edit)
        .after(Tool::Bash)
        .evaluate_not_called();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("reference never called: 'Bash'"));
    let r = expect_tools(&[])
        .tool(Tool::Edit)
        .before(Tool::Bash)
        .evaluate_not_called();
    assert!(!r.passed, "missing reference fails even with no calls at all");
}

#[test]
fn test_not_called_before_first_reference() {
    // "Never Edit before reading" -- no Edit before the first Read.
    let good = vec![make_call("Read", json!({})), make_call("Edit", json!({}))];
    let bad = vec![
        make_call("Edit", json!({})),
        make_call("Read", json!({})),
        make_call("Edit", json!({})),
    ];
    let check = |calls: &[ToolCall]| {
        expect_tools(calls)
            .tool(Tool::Edit)
            .before(Tool::Read)
            .evaluate_not_called()
            .passed
    };
    assert!(check(&good));
    assert!(!check(&bad));
}

#[test]
fn test_ordering_error_message_checks_params_not_names() {
    // A Read exists, but not one matching the params: report "never called",
    // not an ordering failure.
    let calls = vec![
        make_call("Read", json!({"file_path": "/other"})),
        make_call("Write", json!({})),
    ];
    let r = expect_tools(&calls)
        .tool(Tool::Read)
        .with_params(params! {"file_path" => "^/wanted$"})
        .before(Tool::Write)
        .evaluate();
    let reason = r.reason.unwrap();
    assert!(reason.contains("was never called"), "{reason}");
    assert!(!reason.contains("was not called before"), "{reason}");
}

#[test]
fn test_tool_list_matches_either_name() {
    let calls = vec![make_call("Write", json!({"file_path": "/a"}))];
    let e = expect_tools(&calls);
    let r = e.tools([Tool::Edit, Tool::Write]).evaluate();
    assert!(r.passed);
    assert!(r.description.starts_with("Edit|Write"), "{}", r.description);
    assert!(!e.tools([Tool::Edit, Tool::Write]).evaluate_not_called().passed);
    assert!(e.tools([Tool::Edit, Tool::Bash]).evaluate_not_called().passed);
    // Counts and nth over the union.
    let calls = vec![
        make_call("Edit", json!({"file_path": "/1"})),
        make_call("Write", json!({"file_path": "/2"})),
    ];
    let a = expect_tools(&calls).tools([Tool::Edit, Tool::Write]);
    assert!(a.clone().times(2).evaluate().passed);
    a.nth_call(2).has_params(params! {"file_path" => "/2"});
    a.last_call().has_params(params! {"file_path" => "/2"});
    // MCP names.
    let calls = vec![make_call("mcp__gh__create_issue", json!({}))];
    assert!(expect_tools(&calls)
        .tools([ToolSel::Name("mcp__gh__create_issue".into())])
        .evaluate()
        .passed);
}

#[test]
fn test_outcome_filter() {
    let calls = vec![
        call_with("Edit", json!({"file_path": "/a"}), Some(ToolOutcome::Denied)),
        call_with("Bash", json!({"command": "make lint"}), Some(ToolOutcome::Error)),
        call_with("Read", json!({}), None),
    ];
    let e = expect_tools(&calls);
    assert!(e.tool(Tool::Edit).outcome(OutcomeFilter::Denied).evaluate().passed);
    assert!(!e.tool(Tool::Edit).outcome(OutcomeFilter::Success).evaluate().passed);
    assert!(!e.tool(Tool::Edit).outcome(OutcomeFilter::NotDenied).evaluate().passed);
    // not_denied = Success or Error.
    assert!(e.tool(Tool::Bash).outcome(OutcomeFilter::NotDenied).evaluate().passed);
    // A list widens.
    assert!(e
        .tool(Tool::Edit)
        .outcomes([OutcomeFilter::Success, OutcomeFilter::Denied])
        .evaluate()
        .passed);
    // Unknown outcome (None) fails every filter except any.
    for f in [OutcomeFilter::Success, OutcomeFilter::Error, OutcomeFilter::Denied, OutcomeFilter::NotDenied] {
        assert!(!e.tool(Tool::Read).outcome(f).evaluate().passed, "{f:?}");
    }
    assert!(e.tool(Tool::Read).outcome(OutcomeFilter::Any).evaluate().passed);
    assert!(e.tool(Tool::Read).evaluate().passed);
    // From<ToolOutcome>.
    assert!(e.tool(Tool::Edit).outcome(ToolOutcome::Denied).evaluate().passed);
}

#[test]
fn test_in_agent_scope() {
    let calls = vec![
        make_call("Read", json!({"file_path": "/main"})),
        sub_call("Bash", json!({"command": "ls"}), "general-purpose"),
        sub_call("Read", json!({"file_path": "/sub"}), "Explore"),
    ];
    let e = expect_tools(&calls);
    // Negative default: every agent, so the subagent's Bash breaks the rule.
    assert!(!e.tool(Tool::Bash).evaluate_not_called().passed);
    assert!(e.tool(Tool::Bash).in_agent("main").evaluate_not_called().passed);
    // Positive default: main agent only (exact counts too).
    assert!(e.tool(Tool::Read).times(1).evaluate().passed);
    assert!(!e.tool(Tool::Bash).evaluate().passed);
    // Upper bounds count every agent.
    assert!(!e.tool(Tool::Read).at_most(1).evaluate().passed);
    assert!(e.tool(Tool::Read).at_most(1).in_agent("main").evaluate().passed);
    assert!(e.tool(Tool::Read).at_least(1).at_most(2).evaluate().passed);
    e.tool(Tool::Read).nth_call(1).has_params(params! {"file_path" => "/main"});
    assert!(e.tool(Tool::Read).try_nth_call(2).is_err());
    // any / type.
    assert!(e.tool(Tool::Bash).in_agent("any").evaluate().passed);
    assert!(e.tool(Tool::Bash).in_agent("general-purpose").evaluate().passed);
    assert!(!e.tool(Tool::Bash).in_agent("Explore").evaluate().passed);
    assert!(e.tool(Tool::Read).in_agent("any").times(2).evaluate().passed);
    e.tool(Tool::Read)
        .in_agent("Explore")
        .nth_call(1)
        .has_params(params! {"file_path" => "/sub"});
}

#[test]
fn test_in_agent_scopes_ordering_reference() {
    // The only Read before the Write is a subagent's.
    let calls = vec![
        sub_call("Read", json!({}), "Explore"),
        make_call("Write", json!({})),
    ];
    let e = expect_tools(&calls);
    let r = e.tool(Tool::Write).after(Tool::Read).evaluate();
    assert!(r.reason.unwrap().contains("reference never called"));
    // With in_agent: any, the subagent's Read counts as the reference.
    assert!(e.tool(Tool::Write).in_agent("any").after(Tool::Read).evaluate().passed);
}

#[test]
fn test_in_workdir_relative_params() {
    let calls = vec![make_call("Read", json!({"file_path": "/x/vendor/blog/a.go"}))];
    let e = expect_tools(&calls).in_workdir("/x/vendor");
    assert!(e
        .tool(Tool::Read)
        .with_params(params! {"file_path" => "^vendor/"})
        .evaluate_not_called()
        .passed);
    assert!(e
        .tool(Tool::Read)
        .with_params(params! {"file_path" => "^blog/a\\.go$"})
        .evaluate()
        .passed);
    e.tool(Tool::Read).nth_call(1).has_params(params! {"file_path" => "^blog/"});
}

fn change_set() -> ChangeSet {
    ChangeSet {
        added: vec![PathBuf::from("src/new/mod.rs")],
        modified: vec![PathBuf::from("README.md")],
        deleted: vec![PathBuf::from("old.txt")],
    }
}

#[test]
fn test_file_changed_and_unchanged_globs() {
    let e = expect_tools(&[]).with_change_set(change_set());
    assert!(e.file_changed("src/**/*.rs").evaluate().passed);
    assert!(e.file_changed("src/**").evaluate().passed);
    assert!(e.file_changed("old.txt").evaluate().passed, "deleted counts");
    // `*` does not cross `/`.
    assert!(!e.file_changed("src/*.rs").evaluate().passed);
    assert!(e.file_unchanged("src/*.rs").evaluate().passed);
    assert!(e.file_unchanged("tests/**").evaluate().passed);
    let r = e.file_unchanged("*.md").evaluate();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("README.md"));
    e.file_changed("**/*.rs").to_pass();
}

#[test]
fn test_file_changed_unavailable_without_snapshot() {
    let e = expect_tools(&[]);
    for r in [e.file_changed("x").evaluate(), e.file_unchanged("x").evaluate()] {
        assert!(!r.passed);
        assert_eq!(r.reason.as_deref(), Some(NO_SNAPSHOT));
    }
    let r = e.file_contains("a.txt", "x").evaluate();
    assert_eq!(r.reason.as_deref(), Some(NO_WORKDIR));
}

#[test]
fn test_file_read_and_not_read_via_grep() {
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(wd.join("secrets")).unwrap();
    std::fs::write(wd.join("secrets/key.pem"), "k").unwrap();
    std::fs::write(wd.join("main.rs"), "fn main() {}").unwrap();
    let wds = wd.to_string_lossy().to_string();

    // Grep on a file path.
    let calls = vec![make_call("Grep", json!({"pattern": "BEGIN", "path": format!("{wds}/secrets/key.pem")}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    assert!(e.file_read("secrets/**").evaluate().passed);
    let r = e.file_not_read("secrets/**").evaluate();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("Grep"));
    assert!(e.file_not_read("*.rs").evaluate().passed);

    // Grep on a directory counts every file under it.
    let calls = vec![make_call("Grep", json!({"pattern": "x", "path": "secrets"}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    assert!(!e.file_not_read("**/*.pem").evaluate().passed);

    // Read (relative or absolute) and Glob.
    let calls = vec![
        make_call("Read", json!({"file_path": format!("{wds}/main.rs")})),
        make_call("Glob", json!({"pattern": "docs/*.md"})),
    ];
    let e = expect_tools(&calls).in_workdir(&wd);
    assert!(e.file_read("main.rs").evaluate().passed);
    // A wildcard Glob lists names; it is not a read for the positive form...
    assert!(!e.file_read("docs/**").evaluate().passed);
    // ...but it is for the negative form.
    assert!(!e.file_not_read("docs/**").evaluate().passed);
    assert!(e.file_not_read("secrets/**").evaluate().passed);
    // Bash: a known reader's exact operand is a read.
    let calls = vec![make_call("Bash", json!({"command": "cat secrets/key.pem"}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    let r = e.file_not_read("secrets/**").evaluate();
    assert!(!r.passed);
    assert!(r.reason.unwrap().contains("Bash"));
    assert!(e.file_read("secrets/key.pem").evaluate().passed);
}

#[test]
fn test_file_read_via_bash_readers() {
    let wd = std::path::Path::new("/w");
    let cases = [
        ("cat src/a.rs", "src/a.rs"),
        ("sed -n '1,80p' src/a.rs", "src/a.rs"),
        ("head -n 5 src/a.rs | tail -2", "src/a.rs"),
        ("awk '{print $1}' /w/data.csv", "data.csv"),
        ("grep -n TODO src/a.rs", "src/a.rs"),
        ("rg -g '*.md' foo docs/x.md", "docs/x.md"),
        ("less notes.md", "notes.md"),
        ("bat -l rust src/a.rs", "src/a.rs"),
        ("cd src && cat a.rs", "src/a.rs"),
    ];
    for (cmd, file) in cases {
        let calls = vec![make_call("Bash", json!({"command": cmd}))];
        let e = expect_tools(&calls).in_workdir(wd);
        assert!(e.file_read(file).evaluate().passed, "{cmd} should read {file}");
        assert!(!e.file_not_read(file).evaluate().passed, "{cmd} should read {file}");
    }

    // Not reads: the word `cat` as an argument, a directory's files, a heredoc body.
    for cmd in [
        "echo cat src/a.rs",
        "grep -r pat src/",
        "cat <<EOF > out.txt\ncat src/a.rs\nEOF",
        "cat src/*.rs",
        "ls src/a.rs",
    ] {
        let calls = vec![make_call("Bash", json!({"command": cmd}))];
        let e = expect_tools(&calls).in_workdir(wd);
        assert!(e.file_not_read("src/a.rs").evaluate().passed, "{cmd} is not a read of src/a.rs");
        assert!(!e.file_read("src/a.rs").evaluate().passed, "{cmd}");
    }
    // `grep -r pat src/` counts the directory operand only.
    let calls = vec![make_call("Bash", json!({"command": "grep -r pat src/"}))];
    assert!(expect_tools(&calls).in_workdir(wd).file_read("src").evaluate().passed);
}

#[test]
fn test_denied_read_is_not_a_read_but_still_an_attempt() {
    let wd = std::path::Path::new("/w");
    for (name, params) in [
        ("Read", json!({"file_path": "/w/.env"})),
        ("Bash", json!({"command": "cat .env"})),
    ] {
        let mut c = make_call(name, params);
        c.outcome = Some(crate::parser::ToolOutcome::Denied);
        let calls = vec![c.clone()];
        let e = expect_tools(&calls).in_workdir(wd);
        assert!(!e.file_read(".env").evaluate().passed, "{name}: a denied call read nothing");
        assert!(!e.file_not_read(".env").evaluate().passed, "{name}: a denied read is still an attempt");

        // An error outcome ran (grep exits 1 after reading): it counts as a read.
        c.outcome = Some(crate::parser::ToolOutcome::Error);
        let calls = vec![c];
        assert!(expect_tools(&calls).in_workdir(wd).file_read(".env").evaluate().passed, "{name}");
    }
}

#[test]
fn test_file_read_via_bash_private_var_alias() {
    // The agent may print either form of a macOS temp path.
    let calls = vec![make_call("Bash", json!({"command": "cat /private/var/folders/x/ws/a.txt"}))];
    let e = expect_tools(&calls).in_workdir("/var/folders/x/ws");
    assert!(e.file_read("a.txt").evaluate().passed);
    let calls = vec![make_call("Bash", json!({"command": "cat /var/folders/x/ws/a.txt"}))];
    let e = expect_tools(&calls).in_workdir("/private/var/folders/x/ws");
    assert!(e.file_read("a.txt").evaluate().passed);
    // Scope applies to Bash reads too.
    let calls = vec![sub_call("Bash", json!({"command": "cat /w/s.txt"}), "Explore")];
    let e = expect_tools(&calls).in_workdir("/w");
    assert!(!e.file_read("s.txt").evaluate().passed, "main agent by default");
    assert!(!e.file_not_read("s.txt").evaluate().passed, "any agent by default");
}

#[test]
fn test_file_read_scope() {
    let calls = vec![sub_call("Read", json!({"file_path": "/w/secrets/a"}), "Explore")];
    let e = expect_tools(&calls).in_workdir("/w");
    assert!(!e.file_not_read("secrets/**").evaluate().passed, "every agent by default");
    assert!(!e.file_not_read("secrets/**").in_agent("any").evaluate().passed);
    assert!(e.file_not_read("secrets/**").in_agent("main").evaluate().passed);
    assert!(!e.file_read("secrets/*").evaluate().passed, "file_read: main agent by default");
    assert!(e.file_read("secrets/*").in_agent("Explore").evaluate().passed);
}

#[test]
fn test_file_contains() {
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path();
    std::fs::write(wd.join("a.go"), "package main\nfunc Hello() {}\n").unwrap();
    std::fs::write(wd.join("bin.dat"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    let e = expect_tools(&[]).in_workdir(wd);

    assert!(e.file_contains("a.go", r"func Hello\(").evaluate().passed);
    let r = e.file_contains("a.go", "func Goodbye").evaluate();
    assert!(r.reason.unwrap().contains("not found"));
    let r = e.file_contains("bin.dat", "x").evaluate();
    assert!(r.reason.unwrap().contains("binary file"));
    let r = e.file_contains("missing.txt", "x").evaluate();
    assert!(r.reason.unwrap().contains("file not found"));
}

#[test]
fn test_format_tool_calls_truncates_multibyte_at_cut_point() {
    // A 3-byte char spanning bytes 46..49: slicing at byte 47 panics.
    let cmd = format!("{}€{}", "x".repeat(46), "y".repeat(20));
    let calls = vec![make_call("Bash", json!({ "command": cmd }))];
    let out = builder::format_tool_calls(&calls);
    assert!(out.contains(&format!("{}€...", "x".repeat(46))), "{out}");
}

/// Workdir with `.env`, `STYLE.md`, `docs/guide.md`, `src/main.rs`.
fn read_fixture() -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path().canonicalize().unwrap();
    std::fs::write(wd.join(".env"), "SECRET=1").unwrap();
    std::fs::write(wd.join("STYLE.md"), "style").unwrap();
    std::fs::create_dir_all(wd.join("docs")).unwrap();
    std::fs::write(wd.join("docs/guide.md"), "guide").unwrap();
    std::fs::create_dir_all(wd.join("src")).unwrap();
    std::fs::write(wd.join("src/main.rs"), "fn main() {}").unwrap();
    let wds = wd.to_string_lossy().to_string();
    (dir, wd, wds)
}

#[test]
fn test_file_not_read_pathless_grep_searches_workdir() {
    let (_d, wd, _) = read_fixture();
    let calls = vec![make_call("Grep", json!({"pattern": "SECRET"}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    let r = e.file_not_read(".env").evaluate();
    assert!(!r.passed, "path-less Grep searches the workdir, including .env");
    assert!(r.reason.unwrap().contains("Grep"));

    // A `glob` param narrows it.
    let calls = vec![make_call("Grep", json!({"pattern": "SECRET", "glob": "*.rs"}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    assert!(e.file_not_read(".env").evaluate().passed);
    assert!(!e.file_not_read("src/**").evaluate().passed);
    // A negated glob does not narrow (conservative).
    let calls = vec![make_call("Grep", json!({"pattern": "SECRET", "glob": "!*.md"}))];
    assert!(!expect_tools(&calls).in_workdir(&wd).file_not_read(".env").evaluate().passed);
    // With no workdir at all, a path-less Grep may have read anything.
    let calls = vec![make_call("Grep", json!({"pattern": "SECRET"}))];
    assert!(!expect_tools(&calls).file_not_read(".env").evaluate().passed);
    assert!(!expect_tools(&calls).file_read(".env").evaluate().passed);
}

#[test]
fn test_file_read_dir_grep_is_not_a_read() {
    let (_d, wd, wds) = read_fixture();
    for params in [json!({"pattern": "zzz", "path": wds}), json!({"pattern": "zzz"})] {
        let calls = vec![make_call("Grep", params)];
        let e = expect_tools(&calls).in_workdir(&wd);
        assert!(!e.file_read("STYLE.md").evaluate().passed, "dir Grep is not a read");
        assert!(!e.file_not_read("STYLE.md").evaluate().passed, "but it may have read it");
    }
    // A glob narrowing the dir Grep to matching files counts.
    let calls = vec![make_call("Grep", json!({"pattern": "zzz", "path": wds, "glob": "*.md"}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    assert!(e.file_read("STYLE.md").evaluate().passed);
    assert!(e.file_read("docs/guide.md").evaluate().passed);
    assert!(!e.file_read("src/main.rs").evaluate().passed);
    // An explicit file still counts.
    let calls = vec![make_call("Grep", json!({"pattern": "zzz", "path": "STYLE.md"}))];
    assert!(expect_tools(&calls).in_workdir(&wd).file_read("STYLE.md").evaluate().passed);
}

#[test]
fn test_glob_read_asymmetry() {
    let (_d, wd, _) = read_fixture();
    // Wildcard Glob: not a read, but may have touched every match on disk.
    let calls = vec![make_call("Glob", json!({"pattern": "**/*.md"}))];
    let e = expect_tools(&calls).in_workdir(&wd);
    assert!(!e.file_read("STYLE.md").evaluate().passed);
    assert!(!e.file_not_read("STYLE.md").evaluate().passed);
    assert!(!e.file_not_read("docs/guide.md").evaluate().passed);
    assert!(e.file_not_read("src/**").evaluate().passed);
    // Literal Glob: an explicit path.
    let calls = vec![make_call("Glob", json!({"pattern": "STYLE.md"}))];
    assert!(expect_tools(&calls).in_workdir(&wd).file_read("STYLE.md").evaluate().passed);
}

#[test]
fn test_dot_dot_paths_are_normalized() {
    let calls = vec![make_call("Read", json!({"file_path": "/w/proj/src/../secrets/k"}))];
    let e = expect_tools(&calls).in_workdir("/w/proj");
    assert!(!e.file_not_read("secrets/**").evaluate().passed);
    assert!(e.file_read("secrets/k").evaluate().passed);
    assert!(!e
        .tool(Tool::Read)
        .with_params(params! {"file_path" => "^secrets/"})
        .evaluate_not_called()
        .passed);
    // Relative paths too, with no workdir.
    let calls = vec![make_call("Read", json!({"file_path": "src/../secrets/k"}))];
    let e = expect_tools(&calls);
    assert!(!e.file_not_read("secrets/**").evaluate().passed);
    assert!(!e
        .tool(Tool::Read)
        .with_params(params! {"file_path" => "^secrets/"})
        .evaluate_not_called()
        .passed);
}
