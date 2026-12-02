//! Structured, serializable test results.
//!
//! Library code builds these values and never prints; the CLI renders them
//! as text or JSON.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Files the agent added, modified, or deleted in the workdir during a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeSet {
    pub added: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

/// The result of evaluating one assertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionReport {
    /// Stable identifier for this assertion within its test.
    pub id: String,
    /// Human-readable description of the assertion.
    pub description: String,
    pub passed: bool,
    /// Failure (or detail) message, if any.
    pub message: Option<String>,
}

/// The full result of running one test.
///
/// `execute_test` (to be added) will produce this; the CLI only renders it
/// and sets the exit code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestReport {
    /// Test name.
    pub name: String,
    pub assertions: Vec<AssertionReport>,
    pub session_id: Option<String>,
    pub session_log_path: Option<PathBuf>,
    pub workdir: Option<PathBuf>,
    pub change_set: Option<ChangeSet>,
    pub stdout: Option<String>,
    /// Non-fatal issues found while running (e.g. the agent could read the test file).
    pub warnings: Vec<String>,
    /// Facts about the run read from its session log (see [`crate::evidence`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg(feature = "yaml")]
    pub evidence: Option<crate::evidence::Evidence>,
    /// Token usage of the run by kind, from its session log; text output shows
    /// [`crate::ledger::Usage::describe`] (weighted tokens and the split).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::ledger::Usage>,
    /// The model id from the session log; `usage` is priced at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// [`crate::ledger::Usage::weighted`] of `usage` at `model_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weighted_tokens: Option<u64>,
}

impl TestReport {
    /// True when every assertion passed.
    pub fn passed(&self) -> bool {
        self.assertions.iter().all(|a| a.passed)
    }
}

#[cfg(all(test, feature = "yaml"))]
mod tests {
    use super::*;

    fn sample() -> TestReport {
        TestReport {
            name: "sample".to_string(),
            assertions: vec![
                AssertionReport {
                    id: "0".to_string(),
                    description: "Read called".to_string(),
                    passed: true,
                    message: None,
                },
                AssertionReport {
                    id: "1".to_string(),
                    description: "Bash not called".to_string(),
                    passed: false,
                    message: Some("Bash was called 1 time".to_string()),
                },
            ],
            session_id: Some("abc".to_string()),
            session_log_path: Some(PathBuf::from("/tmp/abc.jsonl")),
            workdir: Some(PathBuf::from("/tmp/work")),
            change_set: Some(ChangeSet {
                added: vec![PathBuf::from("new.txt")],
                modified: vec![PathBuf::from("a.txt")],
                deleted: vec![],
            }),
            stdout: Some("done".to_string()),
            warnings: vec!["test file is inside the workdir".to_string()],
            evidence: Some(crate::evidence::Evidence {
                skills_installed: vec!["x".into()],
                skill_not_invoked: true,
                ..Default::default()
            }),
            usage: None,
            model_id: None,
            weighted_tokens: None,
        }
    }

    #[test]
    fn test_report_json_round_trip() {
        let report = sample();
        let json = serde_json::to_string(&report).unwrap();
        let back: TestReport = serde_json::from_str(&json).unwrap();
        assert_eq!(report, back);
        // Reports written before `evidence` existed still parse.
        let mut v: serde_json::Value = serde_json::from_str(&json).unwrap();
        v.as_object_mut().unwrap().remove("evidence");
        let old: TestReport = serde_json::from_value(v).unwrap();
        assert_eq!(old.evidence, None);
    }

    #[test]
    fn test_report_passed() {
        let mut report = sample();
        assert!(!report.passed());
        report.assertions[1].passed = true;
        assert!(report.passed());
        assert!(TestReport::default().passed());
    }
}
