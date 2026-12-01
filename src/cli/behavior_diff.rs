//! `aptitude check --changed --behavior-diff`: run each selected test on the base steering
//! and on the changed steering (N runs each) and diff the tool-call sequences.
//!
//! A measurement, not a verdict: it prints which calls appeared or disappeared (in how many
//! runs of each side), which pairs of steps swapped their first occurrence, and which calls
//! changed how often they were denied. It targets edits no assertion checks: reordered
//! steps, softened rules.
//!
//! Each step is a key: `Bash <script> <subcommand>` (`Bash local_routine.py add`) or
//! `Bash <command> [<subcommand>]`, `Skill <name>`, `Read <file name>`, or the tool name.
//! The base side runs the *current* test file inside the base tree (extracted with `git
//! archive`), so its `context:` paths resolve to the base steering. Runs are recorded in the
//! ledger under the test's path and reused when the same test, steering hash and model ran
//! before.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::parser::{ToolCall, ToolOutcome};

/// One step of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// The step key (see the module docs).
    pub key: String,
    /// The call was denied.
    pub denied: bool,
}

/// The steps of one run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSteps {
    /// The run came from the ledger.
    pub reused: bool,
    /// All assertions passed.
    pub passed: bool,
    /// Steps in call order.
    pub steps: Vec<Step>,
}

/// The behavior diff of one test.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDiff {
    /// Repo-relative test path.
    pub test: PathBuf,
    /// Runs on the base steering.
    pub base: Vec<RunSteps>,
    /// Runs on the changed steering.
    pub changed: Vec<RunSteps>,
    /// The diff, one line each.
    pub lines: Vec<String>,
    /// Why a side could not run.
    pub error: Option<String>,
}

/// The step key of a call.
pub fn step_key(call: &ToolCall) -> String {
    let p = &call.params;
    let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("");
    match call.name.as_str() {
        "Bash" => format!("Bash {}", command_key(s("command"))),
        "Skill" => format!("Skill {}", s("skill")),
        "Read" | "Write" | "Edit" | "NotebookEdit" => {
            let f = s("file_path");
            format!("{} {}", call.name, Path::new(f).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
        }
        "Agent" | "Task" => format!("Agent {}", s("subagent_type")),
        other => other.to_string(),
    }
}

const INTERPRETERS: &[&str] = &["python", "python3", "node", "bash", "sh", "zsh", "deno", "bun", "uv", "npx", "env", "sudo", "time"];

/// `script.py sub` for a script call, else `cmd [sub]`, from the first segment of a command
/// line. Env assignments, interpreters and flags are skipped.
fn command_key(cmd: &str) -> String {
    let segs = crate::steering::refs::shell_segments(cmd);
    let Some(words) = segs.into_iter().find(|w| !w.is_empty()) else { return String::new() };
    let words: Vec<&String> = words
        .iter()
        .filter(|w| !crate::steering::refs::is_env_assignment(w))
        .collect();
    let script = words.iter().position(|w| {
        let base = Path::new(w.as_str()).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        [".py", ".sh", ".mjs", ".js", ".ts", ".rb"].iter().any(|e| base.ends_with(e))
    });
    let sub = |from: usize| {
        words
            .get(from)
            .filter(|w| !w.starts_with('-') && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .map(|w| format!(" {w}"))
            .unwrap_or_default()
    };
    if let Some(i) = script {
        let name = Path::new(words[i].as_str()).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        return format!("{name}{}", sub(i + 1));
    }
    let first = words.iter().position(|w| !INTERPRETERS.contains(&w.as_str()) && !w.starts_with('-')).unwrap_or(0);
    let Some(w) = words.get(first) else { return String::new() };
    let name = Path::new(w.as_str()).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| w.to_string());
    format!("{name}{}", sub(first + 1))
}

/// Steps of a list of calls (main agent and subagents alike).
pub fn steps(calls: &[ToolCall]) -> Vec<Step> {
    calls
        .iter()
        .map(|c| Step { key: step_key(c), denied: c.outcome == Some(ToolOutcome::Denied) })
        .collect()
}

fn present(runs: &[RunSteps], key: &str) -> usize {
    runs.iter().filter(|r| r.steps.iter().any(|s| s.key == key)).count()
}

fn denied(runs: &[RunSteps], key: &str) -> usize {
    runs.iter().map(|r| r.steps.iter().filter(|s| s.key == key && s.denied).count()).sum()
}

/// Runs in which `a` first occurs before `b`'s first occurrence, among runs having both.
fn before(runs: &[RunSteps], a: &str, b: &str) -> (usize, usize) {
    let mut yes = 0;
    let mut both = 0;
    for r in runs {
        let pa = r.steps.iter().position(|s| s.key == a);
        let pb = r.steps.iter().position(|s| s.key == b);
        if let (Some(pa), Some(pb)) = (pa, pb) {
            both += 1;
            if pa < pb {
                yes += 1;
            }
        }
    }
    (yes, both)
}

/// The diff lines between the two sides.
pub fn diff_lines(base: &[RunSteps], changed: &[RunSteps]) -> Vec<String> {
    let (nb, nc) = (base.len(), changed.len());
    let mut keys: Vec<String> = Vec::new();
    for r in base.iter().chain(changed) {
        for s in &r.steps {
            if !keys.contains(&s.key) {
                keys.push(s.key.clone());
            }
        }
    }
    let mut out = Vec::new();
    for k in &keys {
        let (b, c) = (present(base, k), present(changed, k));
        if b == c {
            continue;
        }
        let sign = if c * nb > b * nc { '+' } else { '-' };
        out.push(format!("{sign} `{k}`: in {b}/{nb} base runs, {c}/{nc} changed runs"));
    }
    // Order of first occurrences, for steps present on both sides.
    let common: Vec<&String> = keys.iter().filter(|k| present(base, k) > 0 && present(changed, k) > 0).collect();
    let mut seen = BTreeSet::new();
    for (i, a) in common.iter().enumerate() {
        for b in common.iter().skip(i + 1) {
            let (yb, nb2) = before(base, a, b);
            let (yc, nc2) = (before(changed, a, b).0, before(changed, a, b).1);
            if nb2 == 0 || nc2 == 0 {
                continue;
            }
            // A majority flip: a before b on one side, after it on the other.
            let base_first = yb * 2 > nb2;
            let changed_first = yc * 2 > nc2;
            let base_after = yb * 2 < nb2;
            let changed_after = yc * 2 < nc2;
            if (base_first && changed_after) || (base_after && changed_first) {
                if !seen.insert((a.to_string(), b.to_string())) {
                    continue;
                }
                let (x, y, bx, cx) = if base_first { (a, b, yb, yc) } else { (b, a, nb2 - yb, nc2 - yc) };
                out.push(format!(
                    "~ order: `{x}` before `{y}` in {bx}/{nb2} base runs, {cx}/{nc2} changed runs"
                ));
            }
        }
    }
    for k in &keys {
        let (b, c) = (denied(base, k), denied(changed, k));
        if b != c {
            out.push(format!("! denied `{k}`: {b} in base runs, {c} in changed runs"));
        }
    }
    out
}

/// Settings of a behavior-diff run.
pub struct Settings<'a> {
    /// Repo root.
    pub root: &'a Path,
    /// Runner config (`defaults:`).
    pub config: &'a crate::config::Config,
    /// Model override.
    pub model: Option<&'a str>,
    /// Runs per side.
    pub runs: usize,
    /// The base tree.
    pub base_root: &'a Path,
}

/// Run `test` (repo-relative) on both sides and diff. Progress goes to `progress`.
/// `first_changed` is a report of a run already made on the changed side (the regular check
/// run), reused as its first run.
pub fn run_test(
    s: &Settings,
    test: &Path,
    first_changed: Option<&crate::report::TestReport>,
    progress: &dyn Fn(&str),
) -> TestDiff {
    let mut out = TestDiff { test: test.to_path_buf(), ..Default::default() };
    let base_test = match overlay(s.root, s.base_root, test) {
        Ok(p) => p,
        Err(e) => {
            out.error = Some(format!("base side: {e:#}"));
            return out;
        }
    };
    // Base first, so the changed steering is the ledger's latest for this test.
    match side(s, &base_test, test, None, "base", progress) {
        Ok(r) => out.base = r,
        Err(e) => out.error = Some(format!("base side: {e:#}")),
    }
    match side(s, &s.root.join(test), test, first_changed, "changed", progress) {
        Ok(r) => out.changed = r,
        Err(e) => out.error = Some(format!("changed side: {e:#}")),
    }
    if out.error.is_none() {
        out.lines = diff_lines(&out.base, &out.changed);
    }
    out
}

/// Put the current test file (and its fixture, when the base has none) into the base tree.
fn overlay(root: &Path, base_root: &Path, test: &Path) -> anyhow::Result<PathBuf> {
    let src = root.join(test);
    let dst = base_root.join(test);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&src, &dst)?;
    let opts = crate::yaml::TestOptions::load(&src)?;
    if let Some(fx) = &opts.fixture {
        let (from, to) = (src.parent().unwrap_or(root).join(fx), dst.parent().unwrap_or(base_root).join(fx));
        if from.is_dir() && !to.exists() {
            copy_dir(&from, &to)?;
        }
    }
    Ok(dst)
}

fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    for e in walkdir::WalkDir::new(from).follow_links(true) {
        let e = e?;
        let rel = e.path().strip_prefix(from)?;
        let dst = to.join(rel);
        if e.file_type().is_dir() {
            std::fs::create_dir_all(&dst)?;
        } else {
            std::fs::copy(e.path(), &dst)?;
        }
    }
    Ok(())
}

/// N runs of one side: ledger runs of the same test, steering hash and model first, then new
/// runs (recorded in the ledger under `rel`).
fn side(
    s: &Settings,
    test_path: &Path,
    rel: &Path,
    first: Option<&crate::report::TestReport>,
    label: &str,
    progress: &dyn Fn(&str),
) -> anyhow::Result<Vec<RunSteps>> {
    let (t, o) = crate::yaml::load_test_with_options(test_path)?;
    let settings = crate::experiment::prune::resolved_settings(s.config, &o, s.model);
    let model = settings.model.clone();
    let hash = format!("{:08x}", crate::experiment::prune::steering_hash(test_path, &o, &settings));
    let mut out = Vec::new();
    if let Some(rep) = first {
        if let Some(log) = &rep.session_log_path {
            if let Ok(calls) = crate::parser::parse_jsonl_file(log) {
                out.push(RunSteps { reused: true, passed: rep.passed(), steps: steps(&calls) });
            }
        }
    }
    let mut used: BTreeSet<PathBuf> = first.and_then(|r| r.session_log_path.clone()).into_iter().collect();
    for rec in crate::ledger::read(s.root).iter().rev() {
        if out.len() >= s.runs {
            break;
        }
        let same = rec.test_path == rel
            && rec.arm == crate::ledger::Arm::AsIs
            && rec.steering_hash == hash
            && rec.model == model;
        let Some(log) = rec.session_log.as_ref().filter(|l| same && l.is_file() && !used.contains(*l)) else { continue };
        if let Ok(calls) = crate::parser::parse_jsonl_file(log) {
            used.insert(log.clone());
            out.push(RunSteps { reused: true, passed: rec.passed, steps: steps(&calls) });
        }
    }
    while out.len() < s.runs {
        progress(&format!("behavior-diff {} ({label} steering, run {}/{})", rel.display(), out.len() + 1, s.runs));
        let mut opts = crate::execute::RunOptions::new();
        opts.config = s.config.clone();
        opts.cli.model = s.model.map(str::to_string);
        opts.ledger = Some(crate::evidence::LedgerTarget { root: s.root.to_path_buf(), source: "check".into() });
        opts.ledger_test_path = Some(rel.to_path_buf());
        let rep = crate::execute::execute_test_with_options(&t, &o, test_path, &opts)?;
        let calls = match &rep.session_log_path {
            Some(log) => crate::parser::parse_jsonl_file(log).unwrap_or_default(),
            None => Vec::new(),
        };
        out.push(RunSteps { reused: false, passed: rep.passed(), steps: steps(&calls) });
    }
    Ok(out)
}

/// The text block for `check`'s report.
pub fn render(diffs: &[TestDiff]) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    if diffs.is_empty() {
        return s;
    }
    let _ = writeln!(s, "behavior diff (base steering vs changed):");
    for d in diffs {
        let count = |v: &[RunSteps]| {
            let reused = v.iter().filter(|r| r.reused).count();
            let passed = v.iter().filter(|r| r.passed).count();
            format!("{} runs ({reused} reused), {passed} passed", v.len())
        };
        let _ = writeln!(s, "  {}  base: {}; changed: {}", d.test.display(), count(&d.base), count(&d.changed));
        if let Some(e) = &d.error {
            let _ = writeln!(s, "        error: {e}");
        } else if d.lines.is_empty() {
            let _ = writeln!(s, "        no difference in calls, first-call order or denials");
        }
        for l in &d.lines {
            let _ = writeln!(s, "        {l}");
        }
        let seq = |v: &[RunSteps]| -> String {
            v.first().map(|r| first_occurrences(&r.steps).join(" → ")).unwrap_or_default()
        };
        if !d.lines.is_empty() {
            let _ = writeln!(s, "        base run 1:    {}", clip(&seq(&d.base), 160));
            let _ = writeln!(s, "        changed run 1: {}", clip(&seq(&d.changed), 160));
        }
    }
    s
}

fn first_occurrences(steps: &[Step]) -> Vec<String> {
    let mut seen = BTreeMap::new();
    let mut out = Vec::new();
    for st in steps {
        if seen.insert(st.key.clone(), ()).is_none() {
            out.push(st.key.clone());
        }
    }
    out
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, params: serde_json::Value, denied: bool) -> ToolCall {
        let mut c = ToolCall::new(name, params, "t");
        if denied {
            c.outcome = Some(ToolOutcome::Denied);
        }
        c
    }

    #[test]
    fn keys() {
        let k = |cmd: &str| step_key(&call("Bash", json!({ "command": cmd }), false));
        assert_eq!(k("python3 \"$SKILL_DIR\"/scripts/local_routine.py add --at 2027-03-01"), "Bash local_routine.py add");
        assert_eq!(k("FOO=1 claude plugin details local-routine 2>&1"), "Bash claude plugin");
        assert_eq!(k("grep -A5 '\"SessionStart\"' ~/.claude/settings.json"), "Bash grep");
        assert_eq!(step_key(&call("Read", json!({ "file_path": "/a/b/SKILL.md" }), false)), "Read SKILL.md");
        assert_eq!(step_key(&call("Skill", json!({ "skill": "local-routine" }), false)), "Skill local-routine");
    }

    fn run(keys: &[(&str, bool)]) -> RunSteps {
        RunSteps { reused: false, passed: true, steps: keys.iter().map(|(k, d)| Step { key: k.to_string(), denied: *d }).collect() }
    }

    #[test]
    fn diffs_presence_order_and_denials() {
        let base = vec![
            run(&[("Skill lr", false), ("Bash claude plugin", false), ("Bash local_routine.py add", true)]),
            run(&[("Skill lr", false), ("Bash claude plugin", false), ("Bash local_routine.py add", true)]),
        ];
        let changed = vec![
            run(&[("Skill lr", false), ("Bash local_routine.py add", true), ("Bash claude plugin", false), ("Bash local_routine.py list", false)]),
            run(&[("Skill lr", false), ("Bash local_routine.py add", true), ("Bash local_routine.py add", true)]),
        ];
        let lines = diff_lines(&base, &changed);
        assert_eq!(
            lines,
            [
                "- `Bash claude plugin`: in 2/2 base runs, 1/2 changed runs",
                "+ `Bash local_routine.py list`: in 0/2 base runs, 1/2 changed runs",
                "~ order: `Bash claude plugin` before `Bash local_routine.py add` in 2/2 base runs, 0/1 changed runs",
                "! denied `Bash local_routine.py add`: 2 in base runs, 3 in changed runs",
            ],
            "{lines:#?}"
        );
        assert!(diff_lines(&base, &base).is_empty());
    }
}
