//! The run ledger: one JSON line per agent run that aptitude makes (`run`, `check`, `prune`,
//! `trigger`), appended to `<repo>/.aptitude/runs.jsonl`.
//!
//! Every measurement that needs more than one run reads it: assertion discrimination (as-is
//! vs without-context), prune reusing earlier results, the runtime profile (which skill files
//! the agent opened, which skill fired). Entries hold names, ids, hashes and results — never
//! prompt or file content; the session log path points back to the full record while Claude
//! Code keeps it (~5 weeks).
//!
//! The format is versioned (`v`). Readers skip lines they cannot parse. v2 added `usage`;
//! v1 lines read with `usage: None`.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Ledger format version written by this build.
pub const VERSION: u32 = 2;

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
    /// and resolved run settings (see `run::variant`). Runs with equal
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
    /// Total tokens (input + cache + output), deduplicated by message id. Kept for v1
    /// readers; [`RunRecord::usage`] has the split.
    pub tokens: Option<u64>,
    /// Token usage by kind, from the session log (v2; `None` in v1 lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Token usage of one run, by kind, summed over API calls (deduplicated by message id),
/// main session and subagents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Uncached input tokens.
    pub input: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    /// Input tokens written to the cache with the 5-minute TTL.
    pub cache_write_5m: u64,
    /// Input tokens written to the cache with the 1-hour TTL.
    pub cache_write_1h: u64,
    /// Output tokens (thinking included).
    pub output: u64,
}

impl Usage {
    /// Sonnet-input-equivalent weights: what each kind costs relative to one uncached input
    /// token, in field order (input 1, cache read 0.1, 5m cache write 1.25, 1h cache write 2,
    /// output 5).
    pub const WEIGHTS: [f64; 5] = [1.0, 0.1, 1.25, 2.0, 5.0];

    fn parts(&self) -> [u64; 5] {
        [self.input, self.cache_read, self.cache_write_5m, self.cache_write_1h, self.output]
    }

    /// Weighted tokens: each kind times its [`Usage::WEIGHTS`] entry, rounded.
    pub fn weighted(&self) -> u64 {
        self.parts().iter().zip(Self::WEIGHTS).map(|(n, w)| *n as f64 * w).sum::<f64>().round() as u64
    }

    /// Raw sum of every kind (the v1 `tokens` value).
    pub fn raw(&self) -> u64 {
        self.parts().iter().sum()
    }

    /// Add another run's usage.
    pub fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
        self.output += o.output;
    }

    /// `5,112 weighted (input 12, cache read 20,000, cache write 400 5m + 1,000 1h, output 120)`.
    pub fn describe(&self) -> String {
        format!(
            "{} weighted (input {}, cache read {}, cache write {} 5m + {} 1h, output {})",
            thousands(self.weighted()),
            thousands(self.input),
            thousands(self.cache_read),
            thousands(self.cache_write_5m),
            thousands(self.cache_write_1h),
            thousands(self.output)
        )
    }

    /// Usage of session JSONL text: every `assistant` line's `message.usage`, once per
    /// `message.id`. Cache writes are split by
    /// `usage.cache_creation.ephemeral_{5m,1h}_input_tokens`; writes not covered by that
    /// split count as 5m writes.
    pub fn from_log(log: &str) -> Usage {
        let mut out = Usage::default();
        let mut seen = std::collections::HashSet::new();
        for line in log.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
                continue;
            }
            let msg = &v["message"];
            let Some(u) = msg.get("usage") else { continue };
            if let Some(id) = msg.get("id").and_then(|i| i.as_str()) {
                if !seen.insert(id.to_string()) {
                    continue;
                }
            }
            let n = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            out.input += n(u, "input_tokens");
            out.cache_read += n(u, "cache_read_input_tokens");
            out.output += n(u, "output_tokens");
            let write = n(u, "cache_creation_input_tokens");
            let cc = &u["cache_creation"];
            let (m5, h1) = (n(cc, "ephemeral_5m_input_tokens"), n(cc, "ephemeral_1h_input_tokens"));
            out.cache_write_5m += m5 + write.saturating_sub(m5 + h1);
            out.cache_write_1h += h1;
        }
        out
    }

    /// Usage of a session log plus its `<session>/subagents/*.jsonl`; `None` when the log
    /// cannot be read.
    pub fn from_session(log: &Path) -> Option<Usage> {
        let mut out = Usage::from_log(&std::fs::read_to_string(log).ok()?);
        let sub = log.with_extension("").join("subagents");
        if let Ok(rd) = std::fs::read_dir(&sub) {
            let mut files: Vec<PathBuf> = rd
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect();
            files.sort();
            for f in files {
                if let Ok(t) = std::fs::read_to_string(&f) {
                    out.add(&Usage::from_log(&t));
                }
            }
        }
        Some(out)
    }
}

/// Group digits: 1234567 -> "1,234,567".
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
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

/// Where and as what a run is recorded in the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerTarget {
    /// Project root (`<root>/.aptitude/runs.jsonl`).
    pub root: PathBuf,
    /// `run`, `check`, `trigger`.
    pub source: String,
}

/// Whether the ledger is on for `root`: `ledger: false` in `.aptitude.yaml` turns it off. A
/// config that fails to parse leaves it on (the run reports the config error elsewhere).
pub fn enabled(root: &Path) -> bool {
    crate::config::Config::discover(root).is_none_or(|(c, _)| c.ledger)
}

/// Append `record` unless the ledger is off; on failure return a warning instead of failing
/// the run.
pub fn append_record(root: &Path, record: &RunRecord) -> Option<String> {
    if !enabled(root) {
        return None;
    }
    append(root, record).err().map(|e| format!("could not write the run ledger {}: {e:#}", path(root).display()))
}

/// FNV-1a (32-bit) over `labels` and the contents of `paths` (files, or every file under a
/// directory in path order; symlinks followed), as 8 hex digits.
pub fn content_hash(labels: &[&str], paths: &[&Path]) -> String {
    let mut h: u32 = 0x811c_9dc5;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0193);
    };
    for l in labels {
        feed(l.as_bytes());
    }
    for p in paths {
        let mut files: Vec<PathBuf> = if p.is_dir() {
            walkdir::WalkDir::new(p)
                .follow_links(true)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect()
        } else {
            vec![p.to_path_buf()]
        };
        files.sort();
        for f in files {
            feed(f.strip_prefix(p).unwrap_or(&f).to_string_lossy().as_bytes());
            feed(&std::fs::read(&f).unwrap_or_default());
        }
    }
    format!("{h:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_errors_become_warnings() {
        let d = tempfile::tempdir().unwrap();
        // `.aptitude` is a file, so the ledger directory cannot be created.
        std::fs::write(d.path().join(".aptitude"), "").unwrap();
        let r = rec(Arm::AsIs, true);
        let w = append_record(d.path(), &r).unwrap();
        assert!(w.contains("could not write the run ledger"), "{w}");
        let ok = tempfile::tempdir().unwrap();
        assert!(append_record(ok.path(), &r).is_none());
        assert_eq!(read(ok.path()).len(), 1);
    }

    #[test]
    fn ledger_false_turns_it_off() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".aptitude.yaml"), "ledger: false\n").unwrap();
        assert!(!enabled(d.path()));
        assert!(append_record(d.path(), &rec(Arm::AsIs, true)).is_none());
        assert!(!path(d.path()).exists());
        std::fs::write(d.path().join(".aptitude.yaml"), "ledger: true\n").unwrap();
        assert!(enabled(d.path()));
    }

    #[test]
    fn content_hash_changes_with_content() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), "1").unwrap();
        let a = content_hash(&["x"], &[d.path()]);
        assert_eq!(a.len(), 8);
        assert_eq!(a, content_hash(&["x"], &[d.path()]));
        assert_ne!(a, content_hash(&["y"], &[d.path()]));
        std::fs::write(d.path().join("f"), "2").unwrap();
        assert_ne!(a, content_hash(&["x"], &[d.path()]));
    }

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
            usage: None,
        }
    }

    #[test]
    fn usage_splits_cache_writes_and_weights() {
        let log = [
            r#"{"type":"assistant","message":{"id":"a","usage":{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":20000,"output_tokens":100,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1000}}}}"#,
            r#"{"type":"assistant","message":{"id":"a","usage":{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":20000,"output_tokens":100}}}"#,
            r#"{"type":"assistant","message":{"id":"b","usage":{"input_tokens":2,"cache_creation_input_tokens":400,"output_tokens":20}}}"#,
            "not json",
            r#"{"type":"user","message":{"usage":{"input_tokens":99}}}"#,
        ]
        .join("\n");
        let u = Usage::from_log(&log);
        assert_eq!(u, Usage { input: 12, cache_read: 20000, cache_write_5m: 400, cache_write_1h: 1000, output: 120 });
        assert_eq!(u.raw(), 21532);
        // 12 + 2000 + 500 + 2000 + 600
        assert_eq!(u.weighted(), 5112);
        assert_eq!(
            u.describe(),
            "5,112 weighted (input 12, cache read 20,000, cache write 400 5m + 1,000 1h, output 120)"
        );
    }

    #[test]
    fn v1_lines_read_without_usage() {
        let line = r#"{"v":1,"ts":1,"source":"run","test_path":"t","test_name":"t","arm":{"kind":"as_is"},"steering_hash":"x","model":null,"session_log":null,"passed":true,"assertions":[],"skill_invoked":null,"skills_invoked":[],"tokens":5}"#;
        let r: RunRecord = serde_json::from_str(line).unwrap();
        assert_eq!((r.tokens, r.usage), (Some(5), None));
        let mut r2 = r.clone();
        r2.usage = Some(Usage { input: 1, ..Default::default() });
        let back: RunRecord = serde_json::from_str(&serde_json::to_string(&r2).unwrap()).unwrap();
        assert_eq!(back, r2);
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
