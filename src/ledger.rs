//! The run ledger: one JSON line per agent run that aptitude makes (`run`, `check`, `prune`,
//! `trigger`), appended to `<repo>/.aptitude/runs.jsonl`.
//!
//! Every measurement that needs more than one run reads it: assertion discrimination (as-is
//! vs without-context), prune reusing earlier results, the runtime profile (which skill files
//! the agent opened, which skill fired). Entries hold names, ids, hashes and results — never
//! prompt or file content; the session log path points back to the full record while Claude
//! Code keeps it (~5 weeks).
//!
//! The format is versioned (`v`). Readers skip lines they cannot parse.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Ledger format version written by this build.
pub const VERSION: u32 = 1;

/// File name under `<repo>/.aptitude/`.
pub const FILE: &str = "runs.jsonl";

/// Which variant of the steering a run used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Arm {
    /// The test as written (steering present).
    AsIs,
    /// `--without-context`: the test's `context:` steering removed.
    WithoutContext,
    /// Prune variant: one steering item removed.
    Variant {
        /// The removed item's id.
        item_id: String,
    },
    /// A trigger run for one prompt.
    Trigger {
        /// The skill under test.
        skill: String,
        /// `should` or `should_not`.
        expect: String,
    },
}

/// Pass/fail of one assertion in one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    /// The assertion's stable id.
    pub id: String,
    /// Whether it passed.
    pub passed: bool,
}

/// One agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Ledger format version.
    pub v: u32,
    /// Unix seconds when the run finished.
    pub ts: i64,
    /// Which command made the run: `run`, `check`, `prune`, `trigger`.
    pub source: String,
    /// Repo-relative path of the test file (trigger runs: the prompts file).
    pub test_path: PathBuf,
    /// Test name (trigger runs: the skill name).
    pub test_name: String,
    /// Which steering variant ran.
    pub arm: Arm,
    /// Hash (8 hex) of the steering the run saw: the test file, fixture, `context:` sources
    /// and resolved run settings (see `experiment::prune::steering_hash`). Runs with equal
    /// `(test_path, arm, steering_hash, model)` are repeats of the same experiment.
    pub steering_hash: String,
    /// Model passed to the agent, if any.
    pub model: Option<String>,
    /// Agent session log, if one was found.
    pub session_log: Option<PathBuf>,
    /// Whether the whole run passed (trigger runs: whether the outcome matched `expect`).
    pub passed: bool,
    /// Per-assertion results (empty for trigger runs).
    pub assertions: Vec<AssertionResult>,
    /// For tests whose `context:` installs skills: whether any of them was invoked via the
    /// Skill tool. Trigger runs: whether the skill under test fired. `None` = not applicable.
    pub skill_invoked: Option<bool>,
    /// Skills invoked during the run (Skill tool `skill` values), in order.
    pub skills_invoked: Vec<String>,
    /// Total tokens (input + cache + output), deduplicated by message id.
    pub tokens: Option<u64>,
}

/// `<root>/.aptitude/runs.jsonl`.
pub fn path(root: &Path) -> PathBuf {
    root.join(".aptitude").join(FILE)
}

/// Create `<root>/.aptitude/` if it does not exist. When aptitude creates it, it also writes
/// `.aptitude/.gitignore` containing `*`, so the ledger is never committed. An existing
/// directory (e.g. one holding committed `rules/`) is left as it is.
pub fn ensure_dir(root: &Path) -> std::io::Result<PathBuf> {
    let dir = root.join(".aptitude");
    if !dir.is_dir() {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".gitignore"), "*\n")?;
    }
    Ok(dir)
}

/// Append one record. Creates the directory and file as needed.
pub fn append(root: &Path, record: &RunRecord) -> anyhow::Result<()> {
    ensure_dir(root)?;
    let p = path(root);
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&p)?;
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// All parseable records, oldest first. A missing ledger is an empty list.
pub fn read(root: &Path) -> Vec<RunRecord> {
    let Ok(text) = std::fs::read_to_string(path(root)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<RunRecord>(l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(arm: Arm, passed: bool) -> RunRecord {
        RunRecord {
            v: VERSION,
            ts: 1,
            source: "run".into(),
            test_path: "tests/x/t.aptitude.yaml".into(),
            test_name: "t".into(),
            arm,
            steering_hash: "0000abcd".into(),
            model: Some("sonnet".into()),
            session_log: None,
            passed,
            assertions: vec![AssertionResult { id: "a".into(), passed }],
            skill_invoked: Some(passed),
            skills_invoked: vec![],
            tokens: Some(10),
        }
    }

    #[test]
    fn append_and_read_round_trip_and_skip_garbage() {
        let d = tempfile::tempdir().unwrap();
        append(d.path(), &rec(Arm::AsIs, true)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(path(d.path()))
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        append(d.path(), &rec(Arm::Variant { item_id: "i".into() }, false)).unwrap();
        let all = read(d.path());
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].arm, Arm::Variant { item_id: "i".into() });
    }

    #[test]
    fn created_dir_is_gitignored_existing_one_is_not_touched() {
        let d = tempfile::tempdir().unwrap();
        append(d.path(), &rec(Arm::AsIs, true)).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join(".aptitude/.gitignore")).unwrap(), "*\n");
        let e = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(e.path().join(".aptitude/rules")).unwrap();
        append(e.path(), &rec(Arm::AsIs, true)).unwrap();
        assert!(!e.path().join(".aptitude/.gitignore").exists());
    }

    #[test]
    fn missing_ledger_is_empty() {
        let d = tempfile::tempdir().unwrap();
        assert!(read(d.path()).is_empty());
    }
}
