//! The run plan: what `aptitude run` would start, with the runs it reuses and an estimate
//! of the tokens, before it starts anything.
//!
//! `--list-tests` prints the plan and stops; a real run prints it on stderr first. The whole
//! plan is held to `run.max_runs` (default 60, `--max-runs` overrides) and the optional
//! `run.max_tokens`: over either, `run` prints the plan, runs nothing and exits 2.
//!
//! Estimates are the median weighted tokens ([`RunRecord::weighted`], the same number as
//! the per-run `tokens:` line and `--stats`) of ledger runs of the same test (or trigger
//! file) and model, preferring runs of the same steering. A test with no runs of its own
//! borrows, in order: runs of other tests with the same context hash, then runs of sibling
//! tests (same directory). With none of those it falls back to
//! `run.default_tokens_per_run`, labelled "no history". Every row says which.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{Config, RunSettings};
use crate::ledger::{Arm, RunRecord};

/// Weighted tokens of one ledger run (cache reads at its model's weight, see
/// [`RunRecord::weighted`]). Runs recorded before ledger v2 have only a raw sum, which is
/// not comparable (cache reads counted at full weight): they are not used.
pub fn ledger_estimate(record: &RunRecord) -> Option<u64> {
    record.weighted()
}

/// Tokens per run and what that number is based on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Estimate {
    pub per_run: u64,
    pub basis: String,
}

/// The median of `records` that have a count: those `same` accepts (runs of the same
/// steering) when there are any, else all of them, else `default` ("no history").
pub fn estimate<'a>(
    records: impl IntoIterator<Item = &'a RunRecord>,
    same: Option<&dyn Fn(&RunRecord) -> bool>,
    default: u64,
) -> Estimate {
    let recs: Vec<&RunRecord> = records.into_iter().filter(|r| ledger_estimate(r).is_some()).collect();
    let runs = |n: usize| if n == 1 { "1 ledger run".to_string() } else { format!("{n} ledger runs") };
    if let Some(same) = same {
        let v: Vec<u64> = recs.iter().filter(|r| same(r)).filter_map(|r| ledger_estimate(r)).collect();
        if !v.is_empty() {
            return Estimate { basis: format!("median of {}, same steering", runs(v.len())), per_run: median(v) };
        }
    }
    let v: Vec<u64> = recs.iter().filter_map(|r| ledger_estimate(r)).collect();
    if !v.is_empty() {
        let which = if same.is_some() { ", earlier steering" } else { "" };
        return Estimate { basis: format!("median of {}{which}", runs(v.len())), per_run: median(v) };
    }
    Estimate { per_run: default, basis: "no history".into() }
}

/// Like [`estimate`], but says when the only history is older runs without a usage split.
pub fn estimate_noting_old<'a>(
    records: impl IntoIterator<Item = &'a RunRecord> + Clone,
    same: Option<&dyn Fn(&RunRecord) -> bool>,
    default: u64,
) -> Estimate {
    let e = estimate(records.clone(), same, default);
    let old = records.into_iter().filter(|r| r.usage.is_none() && r.tokens.is_some()).count();
    if e.basis == "no history" && old > 0 {
        return Estimate { basis: format!("no weighted history ({old} older runs)"), ..e };
    }
    e
}

/// For a test with no ledger runs of its own (`rel`, root-relative): the median of other
/// tests' runs of the same arm and model, first those with the context hash `context`, then
/// those in the same directory.
fn borrowed_estimate(records: &[RunRecord], rel: &Path, arm: &Arm, model: Option<&str>, context: Option<&str>) -> Option<Estimate> {
    let others = || {
        records
            .iter()
            .filter(move |r| r.test_path != rel && &r.arm == arm && (model.is_none() || r.model.as_deref() == model))
    };
    let runs = |n: usize| if n == 1 { "1 ledger run".to_string() } else { format!("{n} ledger runs") };
    if let Some(c) = context {
        let v: Vec<u64> =
            others().filter(|r| r.inputs.as_ref().is_some_and(|i| i.context == c)).filter_map(ledger_estimate).collect();
        if !v.is_empty() {
            return Some(Estimate { basis: format!("median of {} of tests with the same context", runs(v.len())), per_run: median(v) });
        }
    }
    let dir = rel.parent().filter(|d| !d.as_os_str().is_empty())?;
    let v: Vec<u64> = others().filter(|r| r.test_path.parent() == Some(dir)).filter_map(ledger_estimate).collect();
    (!v.is_empty()).then(|| Estimate {
        basis: format!("median of {} of sibling tests in {}/", runs(v.len()), dir.display()),
        per_run: median(v),
    })
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2
    }
}

/// What a plan row runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    /// A YAML test.
    Test,
    /// A trigger file.
    Trigger,
    /// A test measured by `--without <item>`.
    Without,
}

/// One test or trigger file in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanRow {
    pub kind: RowKind,
    /// The file: relative to the current directory when under it (the ledger is matched on
    /// the project-relative path).
    pub path: PathBuf,
    pub name: String,
    /// New agent runs.
    pub runs: u64,
    /// Trigger files: most confirmation reruns (every prompt disagreeing). Not counted in
    /// `runs`; they stop at the cap.
    pub confirm_max: u64,
    /// Ledger runs reused instead of run.
    pub reused: u64,
    /// Of `reused`, those with stored results only (session log gone); the others are
    /// re-evaluated on their session logs.
    pub reused_stored: u64,
    pub tokens_per_run: u64,
    /// `runs × tokens_per_run`.
    pub est_tokens: u64,
    /// What `tokens_per_run` is based on.
    pub basis: String,
    /// How `runs` is made up, e.g. `6 prompts × 3 runs (+≤ 12 confirm reruns)`.
    pub detail: String,
}

impl PlanRow {
    fn new(kind: RowKind, path: PathBuf, name: String, runs: u64, est: Estimate, detail: String) -> Self {
        PlanRow {
            kind,
            path,
            name,
            runs,
            confirm_max: 0,
            reused: 0,
            reused_stored: 0,
            tokens_per_run: est.per_run,
            est_tokens: runs * est.per_run,
            basis: est.basis,
            detail,
        }
    }
}

/// The caps a plan is held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub max_runs: u32,
    pub max_tokens: Option<u64>,
}

impl Limits {
    /// `run.max_runs` (or `--max-runs`) and `run.max_tokens`.
    pub fn new(config: &Config, cli_max_runs: Option<u32>) -> Self {
        Limits { max_runs: cli_max_runs.unwrap_or_else(|| config.max_runs()), max_tokens: config.run.max_tokens }
    }
}

/// Everything one `aptitude run` would start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunPlan {
    pub rows: Vec<PlanRow>,
    /// New agent runs over all rows.
    pub runs: u64,
    /// Of `runs`, those of tests (`test` and `without` rows).
    pub test_runs: u64,
    /// Of `runs`, those of trigger files (first pass; confirmation reruns not counted).
    pub trigger_runs: u64,
    /// The test file pattern, for the "only tests" hint (`-p`); set by the caller.
    #[serde(skip)]
    pub test_pattern: Option<String>,
    /// Most trigger confirmation reruns on top (they stop at the cap).
    pub confirm_max: u64,
    pub reused: u64,
    pub est_tokens: u64,
    pub limits: Limits,
    /// Why the plan is over a cap (empty: it is not).
    pub over_cap: Vec<String>,
}

impl RunPlan {
    /// Total `rows` and check them against `limits`.
    pub fn new(rows: Vec<PlanRow>, limits: Limits) -> Self {
        let runs = rows.iter().map(|r| r.runs).sum();
        let est_tokens = rows.iter().map(|r| r.est_tokens).sum();
        let mut over_cap = Vec::new();
        if runs > u64::from(limits.max_runs) {
            over_cap.push(format!(
                "{runs} new runs exceed the cap of {} (run.max_runs in .aptitude.yaml; --max-runs N overrides)",
                limits.max_runs
            ));
        }
        if let Some(t) = limits.max_tokens.filter(|t| est_tokens > *t) {
            over_cap.push(format!(
                "~{} estimated tokens exceed run.max_tokens ({})",
                fmt_tokens(est_tokens),
                fmt_tokens(t)
            ));
        }
        let trigger_runs = rows.iter().filter(|r| r.kind == RowKind::Trigger).map(|r| r.runs).sum();
        RunPlan {
            test_runs: runs - trigger_runs,
            trigger_runs,
            test_pattern: None,
            confirm_max: rows.iter().map(|r| r.confirm_max).sum(),
            reused: rows.iter().map(|r| r.reused).sum(),
            rows,
            runs,
            est_tokens,
            limits,
            over_cap,
        }
    }

    /// Whether the plan is over a cap.
    pub fn over(&self) -> bool {
        !self.over_cap.is_empty()
    }

    /// Runs left under the cap after the plan's first pass (the trigger confirmation budget).
    pub fn runs_left(&self) -> u64 {
        u64::from(self.limits.max_runs).saturating_sub(self.runs)
    }

    /// The plan as text: one line per row, then the totals.
    pub fn render_text(&self) -> String {
        let mut s = String::from("plan:\n");
        if self.rows.is_empty() {
            s.push_str("  nothing to run\n");
        }
        let width = self.rows.iter().map(|r| r.path.display().to_string().len()).max().unwrap_or(0);
        for r in &self.rows {
            let reused = if r.reused > 0 {
                let basis = crate::run::variant::reuse_basis(r.reused as u32, r.reused_stored as u32);
                format!(", {} reusable ({basis})", r.reused)
            } else {
                String::new()
            };
            let _ = writeln!(
                s,
                "  {:<width$}  {}{reused}  ~{} tokens ({}/run: {})",
                r.path.display().to_string(),
                r.detail,
                fmt_tokens(r.est_tokens),
                fmt_tokens(r.tokens_per_run),
                r.basis,
            );
        }
        s.push_str(&self.render_totals());
        s
    }

    /// The totals and cap lines (also under the `--without` plan).
    pub fn render_totals(&self) -> String {
        let mut s = String::new();
        let confirm = if self.confirm_max > 0 { format!(" (+≤ {} confirm reruns)", self.confirm_max) } else { String::new() };
        let tokens = match self.limits.max_tokens {
            Some(t) => format!("~{} tokens est. (cap {})", fmt_tokens(self.est_tokens), fmt_tokens(t)),
            None => format!("~{} tokens est.", fmt_tokens(self.est_tokens)),
        };
        let has_tests = self.rows.iter().any(|r| r.kind != RowKind::Trigger);
        let trigger_files: Vec<String> = self
            .rows
            .iter()
            .filter(|r| r.kind == RowKind::Trigger)
            .map(|r| r.path.file_name().map_or_else(|| r.path.display().to_string(), |f| f.to_string_lossy().into_owned()))
            .fold(Vec::new(), |mut v, f| {
                if !v.contains(&f) {
                    v.push(f);
                }
                v
            });
        let runs = if has_tests && !trigger_files.is_empty() {
            format!(
                "{} test run(s) + {} trigger run(s) ({}) = {} new run(s)",
                self.test_runs,
                self.trigger_runs,
                trigger_files.join(", "),
                self.runs
            )
        } else {
            format!("{} new run(s)", self.runs)
        };
        let _ = writeln!(s, "total: {runs}{confirm} of a cap of {}, {} reused, {tokens}", self.limits.max_runs, self.reused);
        if has_tests && !trigger_files.is_empty() {
            let pattern = self.test_pattern.as_deref().unwrap_or("*.aptitude.yaml");
            let _ = writeln!(s, "only tests: add -p '{pattern}'; only trigger files: name them as PATH");
        }
        for o in &self.over_cap {
            let _ = writeln!(s, "over the cap: {o}; nothing was run");
        }
        s
    }
}

/// `1234` → `1.2k`, `50000` → `50k`, `2500000` → `2.5M`.
pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => format!("{:.1}k", n as f64 / 1e3),
        10_000..=999_999 => format!("{}k", (n + 500) / 1_000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// The plan row of one YAML test run `runs` times (`arm`: as-is or without context).
/// `test` is absolute; `root` is the project whose ledger is read. A test that does not load
/// still gets a row (the run reports the error).
pub fn test_row(
    root: &Path,
    records: &[RunRecord],
    config: &Config,
    cli: &RunSettings,
    test: &Path,
    runs: u32,
    without_context: bool,
) -> PlanRow {
    let rel = crate::evidence::rel_to(root, test);
    let arm = if without_context { Arm::WithoutContext } else { Arm::AsIs };
    let loaded = crate::yaml::load_test_with_options(test).ok();
    let (name, steering) = match &loaded {
        Some((t, opts)) => {
            let settings = crate::run::variant::resolved_settings(config, opts, cli);
            (t.name.clone(), Some(crate::run::variant::Steering::new(t, test, opts, settings)))
        }
        None => (rel.display().to_string(), None),
    };
    // A resolved model must match; with none resolved, any model's runs count (as
    // `--without` reuse does), each against the hash its model gives.
    let model = steering.as_ref().and_then(|s| s.model().map(str::to_string)).or_else(|| cli.model.clone());
    let same = records
        .iter()
        .filter(|r| r.test_path == rel && r.arm == arm && (model.is_none() || r.model == model));
    let same_steering = |r: &RunRecord| steering.as_ref().is_some_and(|s| s.same_version(r));
    let mut est = estimate_noting_old(same, steering.is_some().then_some(&same_steering as &dyn Fn(&RunRecord) -> bool), config.run.default_tokens_per_run.test);
    if est.basis.starts_with("no ") {
        let context = steering.as_ref().map(|s| s.inputs(model.as_deref()).context);
        if let Some(b) = borrowed_estimate(records, &rel, &arm, model.as_deref(), context.as_deref()) {
            est = b;
        }
    }
    let detail = if runs == 1 { "1 run".to_string() } else { format!("{runs} runs") };
    PlanRow::new(RowKind::Test, rel, name, u64::from(runs), est, detail)
}

/// The plan row of one trigger file: `prompts × runs` first-pass runs, and up to
/// `prompts × confirm_runs` confirmation reruns.
#[allow(clippy::too_many_arguments)]
pub fn trigger_row(
    root: &Path,
    records: &[RunRecord],
    config: &Config,
    file: &Path,
    skill: &str,
    prompts: usize,
    runs: u32,
    confirm_runs: u32,
    model: Option<&str>,
) -> PlanRow {
    let rel = crate::evidence::rel_to(root, file);
    let same = records.iter().filter(|r| {
        r.test_path == rel && (model.is_none() || r.model.as_deref() == model) && matches!(&r.arm, Arm::Trigger { skill: s, .. } if s == skill)
    });
    let est = estimate_noting_old(same, None, config.run.default_tokens_per_run.trigger);
    let confirm_max = prompts as u64 * u64::from(confirm_runs);
    let confirm = if confirm_max > 0 { format!(" (+≤ {confirm_max} confirm reruns)") } else { String::new() };
    let detail = format!("{prompts} prompts × {runs} runs{confirm}");
    let mut row = PlanRow::new(RowKind::Trigger, rel, skill.to_string(), prompts as u64 * u64::from(runs), est, detail);
    row.confirm_max = confirm_max;
    row
}

/// The plan rows of a `--without` plan: each selected test's planned new runs (over the
/// three arms) and reused runs, estimated from its as-is runs.
pub fn without_rows(records: &[RunRecord], config: &Config, p: &crate::run::variant::VariantPlan) -> Vec<PlanRow> {
    p.tests
        .iter()
        .filter(|t| t.not_measurable.is_none() && t.not_selected.is_none())
        .map(|t| {
            let same = records.iter().filter(|r| r.test_path == t.test && r.arm == Arm::AsIs);
            let est = estimate_noting_old(same, None, config.run.default_tokens_per_run.test);
            let reused = u64::from(t.as_is.runs + t.without_context.runs + t.without_item.runs);
            let detail = format!("up to {} new run(s) over 3 arms", t.planned_runs);
            let mut row = PlanRow::new(RowKind::Without, t.test.clone(), t.name.clone(), u64::from(t.planned_runs), est, detail);
            row.reused = reused;
            row.reused_stored = u64::from(t.reused_stored);
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(test: &str, hash: &str, model: Option<&str>, tokens: Option<u64>) -> RunRecord {
        RunRecord {
            v: 1,
            ts: 0,
            source: "run".into(),
            test_path: test.into(),
            test_name: test.into(),
            arm: Arm::AsIs,
            steering_hash: hash.into(),
            model: model.map(str::to_string),
            session_log: None,
            passed: true,
            assertions: vec![],
            skill_invoked: None,
            skills_invoked: vec![],
            tokens,
            usage: tokens.map(|t| crate::ledger::Usage { input: t, ..Default::default() }),
            input_hash: None,
            inputs: None,
            facts: None,
            truncated: false,
        }
    }

    #[test]
    fn estimate_prefers_same_steering_then_any_then_default() {
        let r = [
            rec("t", "aaaa", None, Some(10)),
            rec("t", "aaaa", None, Some(30)),
            rec("t", "bbbb", None, Some(1000)),
            rec("t", "bbbb", None, None),
        ];
        let hash = |h: &'static str| move |r: &RunRecord| r.steering_hash == h;
        let e = estimate(&r, Some(&hash("aaaa")), 7);
        assert_eq!(e, Estimate { per_run: 20, basis: "median of 2 ledger runs, same steering".into() });
        let e = estimate(&r, Some(&hash("cccc")), 7);
        assert_eq!(e.per_run, 30);
        assert_eq!(e.basis, "median of 3 ledger runs, earlier steering");
        let e = estimate(&r[2..3], None, 7);
        assert_eq!((e.per_run, e.basis.as_str()), (1000, "median of 1 ledger run"));
        let e = estimate(&r[3..], Some(&hash("bbbb")), 7);
        assert_eq!(e, Estimate { per_run: 7, basis: "no history".into() });
    }

    #[test]
    fn caps_and_totals() {
        let est = |n| Estimate { per_run: n, basis: "no history".into() };
        let rows = vec![
            PlanRow::new(RowKind::Test, "a.aptitude.yaml".into(), "a".into(), 2, est(50_000), "2 runs".into()),
            {
                let mut r = PlanRow::new(RowKind::Trigger, "t.yaml".into(), "s".into(), 9, est(35_000), "3 prompts × 3 runs".into());
                r.confirm_max = 6;
                r
            },
        ];
        let p = RunPlan::new(rows.clone(), Limits { max_runs: 60, max_tokens: None });
        assert_eq!((p.runs, p.confirm_max, p.est_tokens), (11, 6, 415_000));
        assert!(!p.over());
        assert_eq!(p.runs_left(), 49);
        assert_eq!((p.test_runs, p.trigger_runs), (2, 9));
        let text = p.render_text();
        assert!(text.contains("~100k tokens (50k/run: no history)"), "{text}");
        assert!(
            text.contains(
                "total: 2 test run(s) + 9 trigger run(s) (t.yaml) = 11 new run(s) (+≤ 6 confirm reruns) of a cap of 60, 0 reused, ~415k tokens est.\n\
                 only tests: add -p '*.aptitude.yaml'; only trigger files: name them as PATH\n"
            ),
            "{text}"
        );
        let only_tests = RunPlan::new(rows[..1].to_vec(), Limits { max_runs: 60, max_tokens: None }).render_text();
        assert!(only_tests.contains("total: 2 new run(s) of a cap of 60") && !only_tests.contains("only tests"), "{only_tests}");

        let p = RunPlan::new(rows.clone(), Limits { max_runs: 10, max_tokens: None });
        assert!(p.over());
        assert!(p.render_text().contains("over the cap: 11 new runs exceed the cap of 10"));
        let p = RunPlan::new(rows, Limits { max_runs: 60, max_tokens: Some(400_000) });
        assert!(p.over() && p.over_cap[0].contains("run.max_tokens"));
    }

    #[test]
    fn reused_rows_say_how_results_are_got() {
        let est = Estimate { per_run: 1000, basis: "no history".into() };
        let mut row = PlanRow::new(RowKind::Without, "t.aptitude.yaml".into(), "t".into(), 1, est, "up to 1 new run(s) over 3 arms".into());
        row.reused = 5;
        let text = RunPlan::new(vec![row.clone()], Limits { max_runs: 60, max_tokens: None }).render_text();
        assert!(text.contains(", 5 reusable (re-evaluated on logs)"), "{text}");
        row.reused_stored = 2;
        let text = RunPlan::new(vec![row], Limits { max_runs: 60, max_tokens: None }).render_text();
        assert!(text.contains(", 5 reusable (re-evaluated on logs, 2 stored (logs gone))"), "{text}");
    }

    #[test]
    fn tests_without_runs_borrow_from_same_context_then_siblings() {
        let ctx = |r: &mut RunRecord, c: &str| {
            r.inputs = Some(crate::ledger::Inputs { prompt: "p".into(), fixture: "f".into(), context: c.into(), settings: "s".into() })
        };
        let mut same_ctx = rec("other/a.aptitude.yaml", "h", None, Some(100));
        ctx(&mut same_ctx, "c1");
        let sib1 = rec("tests/x/b.aptitude.yaml", "h", None, Some(20));
        let sib2 = rec("tests/x/c.aptitude.yaml", "h", None, Some(30));
        let trigger = RunRecord { arm: Arm::Trigger { skill: "s".into(), expect: "should".into() }, ..rec("tests/x/triggers.yaml", "h", None, Some(999)) };
        let records = vec![same_ctx, sib1, sib2, trigger];
        let me = Path::new("tests/x/a.aptitude.yaml");
        let e = borrowed_estimate(&records, me, &Arm::AsIs, None, Some("c1")).unwrap();
        assert_eq!(e, Estimate { per_run: 100, basis: "median of 1 ledger run of tests with the same context".into() });
        let e = borrowed_estimate(&records, me, &Arm::AsIs, None, Some("c2")).unwrap();
        assert_eq!(e, Estimate { per_run: 25, basis: "median of 2 ledger runs of sibling tests in tests/x/".into() });
        assert_eq!(borrowed_estimate(&records, Path::new("tests/y/a.aptitude.yaml"), &Arm::AsIs, None, None), None);
        assert_eq!(borrowed_estimate(&records, me, &Arm::AsIs, Some("opus"), None), None, "other models' runs do not count");
    }

    #[test]
    fn model_aware_estimates() {
        let mut r = rec("t", "h", None, None);
        r.usage = Some(crate::ledger::Usage { cache_read: 10_000, ..Default::default() });
        assert_eq!(ledger_estimate(&r), Some(1000));
        r.facts = Some(crate::ledger::RunFacts { model_id: Some("claude-sonnet-5-5".into()), ..Default::default() });
        assert_eq!(ledger_estimate(&r), Some(500));
    }

    #[test]
    fn token_format() {
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(1234), "1.2k");
        assert_eq!(fmt_tokens(50_000), "50k");
        assert_eq!(fmt_tokens(2_500_000), "2.5M");
    }
}
