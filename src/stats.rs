//! Assertion discrimination from the run ledger.
//!
//! For each test, over the runs of its latest steering (same `steering_hash` and model):
//! each assertion's pass rate as-is vs `--without-context`, and the test's as-is pass rate
//! over its last N runs. As-is runs of earlier steering are summarized separately and never
//! merged into a label. Labels ([`Label`]) are names for measurements, not verdicts (design
//! doc §6.2); each carries a [`Label::why`] description, printed as a legend.
//!
//! A gap counts as `discriminates` only when it is at least `stats.min_gap`, every arm has
//! `stats.min_runs` runs, and the gap is more than one run or its two-sided Fisher exact p
//! ([`fisher_p`]) is at most `stats.max_p`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::ledger::{Arm, AssertionResult, RunFacts, RunRecord, Usage};
use crate::parser::ToolCall;
use crate::yaml::{Assertion, Test};

/// Below this many runs per arm a measurement is marked "low n".
pub const LOW_N: u32 = 5;

/// `stats:` in `.aptitude.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsConfig {
    /// Smallest as-is vs without-context rate difference labeled `discriminates`.
    pub min_gap: f64,
    /// Fewest runs per arm for a measured label.
    pub min_runs: u32,
    /// A gap of a single run counts only when its two-sided Fisher exact p is at most this.
    pub max_p: f64,
    /// The as-is pass rate covers this many latest runs.
    pub last: usize,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self { min_gap: 0.5, min_runs: 3, max_p: 0.2, last: 10 }
    }
}

impl StatsConfig {
    /// Read `stats:` from the config file at `path` (other keys are ignored).
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct File {
            stats: StatsConfig,
        }
        let Some(path) = path else { return Ok(Self::default()) };
        let text = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let s = serde_yaml::from_str::<File>(&text)
            .with_context(|| format!("Failed to parse {}", path.display()))?
            .stats;
        if !(0.0..=1.0).contains(&s.min_gap) {
            anyhow::bail!("{}: stats.min_gap must be between 0 and 1", path.display());
        }
        if !(0.0..=1.0).contains(&s.max_p) {
            anyhow::bail!("{}: stats.max_p must be between 0 and 1", path.display());
        }
        Ok(s)
    }
}

/// A name for a measurement. Serialized as `{name, why}`; deserialized from either that or
/// the bare name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Label {
    Discriminates,
    Guard,
    FailsInBoth,
    NoGap,
    InsufficientData,
    InvocationProxy,
    /// `run --without` item column: removing the item moved the assertion.
    Changed,
    /// `run --without` item column: removing the item did not move the assertion.
    Unchanged,
}

impl Label {
    /// Every label, in documentation order.
    pub const ALL: [Label; 8] = [
        Label::Discriminates,
        Label::Guard,
        Label::FailsInBoth,
        Label::NoGap,
        Label::InsufficientData,
        Label::InvocationProxy,
        Label::Changed,
        Label::Unchanged,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Label::Discriminates => "discriminates",
            Label::Guard => "guard",
            Label::FailsInBoth => "fails in both",
            Label::NoGap => "no gap",
            Label::InsufficientData => "insufficient data",
            Label::InvocationProxy => "invocation-proxy",
            Label::Changed => "changed",
            Label::Unchanged => "unchanged",
        }
    }

    /// What the label is based on (the legend line; `docs/yaml-api.md` has the same table).
    pub fn why(self) -> &'static str {
        match self {
            Label::Discriminates => {
                "The two pass rates differ by at least `stats.min_gap`, and the gap is more than one run or its two-sided Fisher exact p is at most `stats.max_p`."
            }
            Label::Guard => "Passes in every run of both arms (typically `called: false`).",
            Label::FailsInBoth => "Fails in every run of both arms.",
            Label::NoGap => "The pass rates differ by less than `stats.min_gap`.",
            Label::InsufficientData => {
                "Fewer than `stats.min_runs` runs in an arm, or a gap of a single run whose Fisher p is above `stats.max_p`."
            }
            Label::InvocationProxy => {
                "Static: a positive assertion whose params name a file that only exists inside an installed skill, so it passes only if the skill fired."
            }
            Label::Changed => "`run --without` item column: as-is vs without the item measures as `discriminates`.",
            Label::Unchanged => {
                "`run --without` item column: both arms have enough runs and as-is vs without the item does not measure as `discriminates`."
            }
        }
    }

    pub fn from_name(name: &str) -> Option<Label> {
        Label::ALL.into_iter().find(|l| l.name() == name)
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for Label {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Label", 2)?;
        st.serialize_field("name", self.name())?;
        st.serialize_field("why", self.why())?;
        st.end()
    }
}

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Obj { name: String },
        }
        let name = match Repr::deserialize(d)? {
            Repr::Name(n) | Repr::Obj { name: n } => n,
        };
        Label::from_name(&name).ok_or_else(|| serde::de::Error::custom(format!("unknown label `{name}`")))
    }
}

/// A legend for the labels that appear, in first-appearance order (duplicates dropped):
/// `  labels:` then one `    <name>  <why>` line each. Empty when there are none.
pub fn legend(labels: impl IntoIterator<Item = Label>) -> String {
    let mut seen: Vec<Label> = Vec::new();
    for l in labels {
        if !seen.contains(&l) {
            seen.push(l);
        }
    }
    if seen.is_empty() {
        return String::new();
    }
    let w = seen.iter().map(|l| l.name().len()).max().unwrap_or(0);
    let mut s = String::from("  labels:\n");
    for l in seen {
        s.push_str(&format!("    {:<w$}  {}\n", l.name(), l.why()));
    }
    s
}

/// Passes out of runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub passed: u32,
    pub runs: u32,
}

impl Tally {
    fn add(&mut self, passed: bool) {
        self.runs += 1;
        self.passed += passed as u32;
    }

    /// `passed / runs`, `None` without runs.
    pub fn rate(&self) -> Option<f64> {
        (self.runs > 0).then(|| self.passed as f64 / self.runs as f64)
    }
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.runs == 0 {
            write!(f, "-")
        } else {
            write!(f, "{}/{}", self.passed, self.runs)
        }
    }
}

/// Two-sided Fisher exact p for the 2x2 table of `a` vs `b` (passes and failures): the
/// summed probability of every table with the same margins that is at most as likely as the
/// observed one. 1 when an arm has no runs.
pub fn fisher_p(a: Tally, b: Tally) -> f64 {
    let (x1, n1, x2, n2) = (a.passed.min(a.runs), a.runs, b.passed.min(b.runs), b.runs);
    if n1 == 0 || n2 == 0 {
        return 1.0;
    }
    let n = (n1 + n2) as usize;
    let k = x1 + x2;
    let mut lf = vec![0.0f64; n + 1];
    for i in 1..=n {
        lf[i] = lf[i - 1] + (i as f64).ln();
    }
    let ln_c = |n: u32, r: u32| lf[n as usize] - lf[r as usize] - lf[(n - r) as usize];
    let prob = |x: u32| (ln_c(n1, x) + ln_c(n2, k - x) - ln_c(n1 + n2, k)).exp();
    let obs = prob(x1);
    let lo = k.saturating_sub(n2);
    let hi = k.min(n1);
    let p: f64 = (lo..=hi).map(prob).filter(|&p| p <= obs * (1.0 + 1e-7)).sum();
    p.min(1.0)
}

/// `n=3/arm` (or `n=3 vs 2` when the arms differ), with `, low n` below [`LOW_N`].
pub fn n_phrase(a: u32, b: u32) -> String {
    let mut s = if a == b { format!("n={a}/arm") } else { format!("n={a} vs {b}") };
    if a.min(b) < LOW_N {
        s.push_str(", low n");
    }
    s
}

/// The measured label for two tallies (as-is first).
pub fn measured_label(as_is: Tally, other: Tally, cfg: &StatsConfig) -> Label {
    let (Some(a), Some(w)) = (as_is.rate(), other.rate()) else { return Label::InsufficientData };
    if as_is.runs < cfg.min_runs || other.runs < cfg.min_runs {
        return Label::InsufficientData;
    }
    if (a - w).abs() + 1e-9 >= cfg.min_gap {
        if as_is.passed.abs_diff(other.passed) >= 2 || fisher_p(as_is, other) <= cfg.max_p + 1e-9 {
            Label::Discriminates
        } else {
            Label::InsufficientData
        }
    } else if a == 1.0 && w == 1.0 {
        Label::Guard
    } else if a == 0.0 && w == 0.0 {
        Label::FailsInBoth
    } else {
        Label::NoGap
    }
}

/// One assertion's rates and labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionStats {
    pub id: String,
    pub as_is: Tally,
    pub without_context: Tally,
    /// Two-sided Fisher exact p of as-is vs without context (`None` when an arm has no runs).
    #[serde(default)]
    pub p: Option<f64>,
    /// Measured label first, then static ones.
    pub labels: Vec<Label>,
}

/// One test's stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestStats {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    /// The latest steering version ([`RunRecord::version`]).
    pub steering_hash: String,
    pub model: Option<String>,
    /// Runs on the current steering, per arm.
    #[serde(default)]
    pub as_is_runs: u32,
    #[serde(default)]
    pub without_context_runs: u32,
    /// Whole-test passes over the last `stats.last` as-is runs.
    pub as_is_recent: Tally,
    /// `0 < as_is_recent < 1`.
    pub flaky: bool,
    /// As-is runs in which an installed skill was invoked (only runs that record it).
    pub skill_invoked: Tally,
    pub assertions: Vec<AssertionStats>,
}

/// How `run --stats` groups runs into versions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum By {
    /// One table per test, a row per steering version of the test.
    #[default]
    Test,
    /// One table per group of tests sharing a context hash, a row per context version
    /// (runs of every test in the group pooled).
    Context,
}

/// Everything `run --stats` prints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsReport {
    /// As-is runs per version.
    pub versions: Vec<VersionTable>,
    /// Assertion discrimination on the latest steering.
    pub tests: Vec<TestStats>,
}

/// As-is runs of one test (or of tests sharing a context), one row per version, oldest
/// first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionTable {
    /// The tests whose runs are in the table (repo-relative).
    pub tests: Vec<PathBuf>,
    pub by: By,
    pub model: Option<String>,
    pub rows: Vec<VersionRow>,
    /// Denials in the latest version's runs that the previous version's runs did not have
    /// (with a single version: all of its denials).
    pub new: Vec<DenialSummary>,
    /// Denials in the latest version's runs that the previous version's runs also had.
    pub still: Vec<DenialSummary>,
    /// Denials of earlier versions that the latest version's runs no longer have.
    pub gone: Vec<DenialSummary>,
    /// Model ids of the runs with their cache-read weight (`wtok`).
    pub cache_read_weights: Vec<(String, f64)>,
}

/// One version's as-is runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionRow {
    /// `input_hash` (v3), else `steering_hash`; with `by: context`, the context hash. A `~`
    /// prefix marks a context hash taken from the skill text loaded in the session log
    /// (records before v3, which have no context hash).
    pub version: String,
    /// What changed from the previous row: `context`, `fixture`, `prompt`, `settings`;
    /// `test file` for records before v3 whose loaded skill text did not change (their
    /// hash covers the whole test file, assertions included).
    pub changed: Vec<String>,
    pub runs: u32,
    /// Whole-test passes: the current assertions evaluated on each session log, or the
    /// stored results when the log is gone (`stored`).
    pub pass: Tally,
    /// Runs whose pass is the stored result.
    pub stored: u32,
    /// Means per run over the runs with facts (`None`: no run has them).
    pub calls: Option<f64>,
    pub denied: Option<f64>,
    pub errored: Option<f64>,
    pub api_calls: Option<f64>,
    /// Mean weighted tokens per run (cache reads at the model's weight).
    pub wtok: Option<f64>,
    /// `wtok` relative to the previous row with tokens (−0.25 = 25% fewer).
    pub wtok_change: Option<f64>,
}

/// One kind of denial (tool, shape, reason code) over a set of runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DenialSummary {
    pub tool: String,
    pub shape: String,
    pub reason_code: Option<String>,
    /// `reason_code` as plain text ([`crate::reasons::describe`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Denials of this kind.
    pub count: u32,
    /// Runs with at least one.
    pub runs: u32,
    /// Runs considered.
    pub of: u32,
    /// Expected by the test ([`LogEval::expects_denial`]): a `called: true` assertion with
    /// `outcome: denied` targets the call, or one with `outcome: any` while the test's
    /// `allowed_tools` do not cover it.
    pub expected: bool,
    /// `gone`: the last version that had it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
}

/// One ledger record as the stats see it: results re-evaluated on the session log when it
/// is there, facts derived from the log for records before v3.
struct View<'a> {
    r: &'a RunRecord,
    assertions: Vec<AssertionResult>,
    passed: bool,
    stored: bool,
    facts: Option<RunFacts>,
    /// Parallel to `facts.denials`: [`LogEval::expects_denial`].
    expected: Vec<bool>,
    wtok: Option<u64>,
    /// `inputs.context` (v3) or `~<hash of the skill text loaded in the log>`.
    context: Option<String>,
}

fn views<'a>(root: &Path, records: &'a [RunRecord], keep: impl Fn(&RunRecord) -> bool) -> Vec<View<'a>> {
    let mut evals: HashMap<PathBuf, Option<LogEval>> = HashMap::new();
    let mut out = Vec::new();
    for r in records.iter().filter(|r| keep(r)) {
        let eval = evals.entry(r.test_path.clone()).or_insert_with(|| LogEval::load(&root.join(&r.test_path)));
        let read = r.session_log.as_deref().and_then(LogRead::open);
        let (assertions, stored) = match (eval.as_ref(), read.as_ref()) {
            (Some(e), Some(l)) => (e.on_read(l, &r.assertions), false),
            _ => (r.assertions.clone(), true),
        };
        let passed = if stored { r.passed } else { assertions.iter().all(|a| a.passed) };
        let (facts, expected) = match &read {
            Some(l) => {
                let f = RunFacts::from_parts(&l.calls, &l.texts);
                let expected = l
                    .calls
                    .iter()
                    .filter(|c| c.is_denied())
                    .map(|c| eval.as_ref().is_some_and(|e| e.expects_denial(c, l.workdir.as_deref())))
                    .collect();
                (Some(f), expected)
            }
            None => {
                let n = r.facts.as_ref().map_or(0, |f| f.denials.len());
                (r.facts.clone(), vec![false; n])
            }
        };
        let usage = r.usage.or_else(|| {
            read.as_ref().map(|l| {
                let mut u = Usage::default();
                for t in &l.texts {
                    u.add(&Usage::from_log(t));
                }
                u
            })
        });
        let model_id = facts.as_ref().and_then(|f| f.model_id.clone()).or_else(|| r.model_id());
        let wtok = usage.map(|u| u.weighted(model_id.as_deref()));
        let context = r
            .inputs
            .as_ref()
            .map(|i| i.context.clone())
            .or_else(|| read.as_ref().and_then(|l| l.seen_context()).map(|h| format!("~{h}")));
        out.push(View { r, assertions, passed, stored, facts, expected, wtok, context });
    }
    out
}

/// Stats for every test in the ledger (or only `tests`, repo-relative), in path order.
pub fn compute(root: &Path, records: &[RunRecord], tests: Option<&[PathBuf]>, cfg: &StatsConfig) -> Vec<TestStats> {
    report(root, records, tests, cfg, By::Test).tests
}

/// The version tables (grouped `by`) and the discrimination stats.
pub fn report(root: &Path, records: &[RunRecord], tests: Option<&[PathBuf]>, cfg: &StatsConfig, by: By) -> StatsReport {
    let relevant =
        |r: &RunRecord| matches!(r.arm, Arm::AsIs | Arm::WithoutContext) && tests.is_none_or(|t| t.contains(&r.test_path));
    let all = views(root, records, relevant);
    let mut paths: Vec<&PathBuf> = all.iter().map(|v| &v.r.test_path).collect();
    paths.sort();
    paths.dedup();
    let mut out = Vec::new();
    let mut tables = Vec::new();
    for path in paths {
        let of_test: Vec<&View> = all.iter().filter(|v| &v.r.test_path == path).collect();
        let Some(latest) = of_test.last().map(|v| v.r) else { continue };
        if by == By::Test {
            let as_is: Vec<&View> =
                of_test.iter().copied().filter(|v| v.r.arm == Arm::AsIs && v.r.model == latest.model).collect();
            if !as_is.is_empty() {
                tables.push(version_table(vec![path.clone()], By::Test, latest.model.clone(), &as_is, |v| {
                    Some(v.r.version().to_string())
                }));
            }
        }
        let group: Vec<&View> = of_test
            .iter()
            .copied()
            .filter(|v| v.r.version() == latest.version() && v.r.model == latest.model)
            .collect();
        let as_is: Vec<&View> = group.iter().copied().filter(|v| v.r.arm == Arm::AsIs).collect();
        let without_n = group.iter().filter(|v| v.r.arm == Arm::WithoutContext).count() as u32;
        let mut recent = Tally::default();
        for v in as_is.iter().rev().take(cfg.last.max(1)) {
            recent.add(v.passed);
        }
        let mut invoked = Tally::default();
        for v in &as_is {
            if let Some(i) = v.r.skill_invoked {
                invoked.add(i);
            }
        }
        let mut ids: Vec<String> = group.last().map(|v| v.assertions.iter().map(|a| a.id.clone()).collect()).unwrap_or_default();
        for v in &group {
            for a in &v.assertions {
                if !ids.contains(&a.id) {
                    ids.push(a.id.clone());
                }
            }
        }
        let proxies = invocation_proxies(root, path, &ids);
        let assertions = ids
            .iter()
            .map(|id| {
                let mut t = (Tally::default(), Tally::default());
                for v in &group {
                    if let Some(a) = v.assertions.iter().find(|a| &a.id == id) {
                        match v.r.arm {
                            Arm::AsIs => t.0.add(a.passed),
                            _ => t.1.add(a.passed),
                        }
                    }
                }
                let mut labels = vec![measured_label(t.0, t.1, cfg)];
                if proxies.contains(id) {
                    labels.push(Label::InvocationProxy);
                }
                let p = (t.0.runs > 0 && t.1.runs > 0).then(|| fisher_p(t.0, t.1));
                AssertionStats { id: id.clone(), as_is: t.0, without_context: t.1, p, labels }
            })
            .collect();
        let rate = recent.rate();
        out.push(TestStats {
            test: path.clone(),
            name: latest.test_name.clone(),
            steering_hash: latest.version().to_string(),
            model: latest.model.clone(),
            as_is_runs: as_is.len() as u32,
            without_context_runs: without_n,
            as_is_recent: recent,
            flaky: rate.is_some_and(|r| r > 0.0 && r < 1.0),
            skill_invoked: invoked,
            assertions,
        });
    }
    if by == By::Context {
        tables = context_tables(&all);
    }
    StatsReport { versions: tables, tests: out }
}

/// Tables of as-is runs pooled by context hash: per model, tests are grouped when their runs
/// share a context hash (directly or through another test).
fn context_tables(all: &[View]) -> Vec<VersionTable> {
    let as_is: Vec<&View> = all.iter().filter(|v| v.r.arm == Arm::AsIs).collect();
    let mut models: Vec<Option<String>> = as_is.iter().map(|v| v.r.model.clone()).collect();
    models.sort();
    models.dedup();
    let mut out = Vec::new();
    for model in models {
        let runs: Vec<&View> = as_is.iter().copied().filter(|v| v.r.model == model).collect();
        // Groups of tests linked by a shared context hash.
        let mut groups: Vec<(Vec<PathBuf>, Vec<String>)> = Vec::new();
        for v in &runs {
            let t = &v.r.test_path;
            let linked: Vec<usize> = groups
                .iter()
                .enumerate()
                .filter(|(_, (ts, cs))| ts.contains(t) || v.context.as_ref().is_some_and(|c| cs.contains(c)))
                .map(|(i, _)| i)
                .collect();
            let mut merged: (Vec<PathBuf>, Vec<String>) = (vec![t.clone()], v.context.iter().cloned().collect());
            for i in linked.into_iter().rev() {
                let (ts, cs) = groups.remove(i);
                merged.0.extend(ts);
                merged.1.extend(cs);
            }
            merged.0.sort();
            merged.0.dedup();
            merged.1.dedup();
            groups.push(merged);
        }
        groups.sort();
        for (tests, _) in groups {
            let members: Vec<&View> = runs.iter().copied().filter(|v| tests.contains(&v.r.test_path)).collect();
            out.push(version_table(tests, By::Context, model.clone(), &members, |v| v.context.clone()));
        }
    }
    out
}

/// The version table of `runs` (oldest first), rows keyed by `key` in order of first
/// appearance (runs without a key form a `-` row).
fn version_table(
    tests: Vec<PathBuf>,
    by: By,
    model: Option<String>,
    runs: &[&View],
    key: impl Fn(&View) -> Option<String>,
) -> VersionTable {
    let mut order: Vec<String> = Vec::new();
    let mut members: HashMap<String, Vec<&View>> = HashMap::new();
    for v in runs {
        let k = key(v).unwrap_or_else(|| "-".into());
        if !members.contains_key(&k) {
            order.push(k.clone());
        }
        members.entry(k).or_default().push(v);
    }
    let mut rows: Vec<VersionRow> = Vec::new();
    let mut prev: Option<&[&View]> = None;
    for k in &order {
        let vs = &members[k];
        let mean = |f: &dyn Fn(&RunFacts) -> u32| {
            let xs: Vec<f64> = vs.iter().filter_map(|v| v.facts.as_ref()).map(|x| f(x) as f64).collect();
            (!xs.is_empty()).then(|| xs.iter().sum::<f64>() / xs.len() as f64)
        };
        let w: Vec<f64> = vs.iter().filter_map(|v| v.wtok).map(|x| x as f64).collect();
        let wtok = (!w.is_empty()).then(|| w.iter().sum::<f64>() / w.len() as f64);
        let wtok_change = match (wtok, rows.iter().rev().find_map(|r| r.wtok)) {
            (Some(a), Some(b)) if b > 0.0 => Some(a / b - 1.0),
            _ => None,
        };
        let changed = match (by, prev) {
            (_, None) => Vec::new(),
            (By::Context, Some(_)) => vec!["context".to_string()],
            (By::Test, Some(p)) => changed_parts(p[0], vs[0]),
        };
        let mut pass = Tally::default();
        for v in vs {
            pass.add(v.passed);
        }
        rows.push(VersionRow {
            version: k.clone(),
            changed,
            runs: vs.len() as u32,
            pass,
            stored: vs.iter().filter(|v| v.stored).count() as u32,
            calls: mean(&|f| f.calls.total),
            denied: mean(&|f| f.calls.denied),
            errored: mean(&|f| f.calls.errored),
            api_calls: mean(&|f| f.api_calls),
            wtok,
            wtok_change,
        });
        prev = Some(vs);
    }
    let latest = order.last().map(|k| members[k].as_slice()).unwrap_or(&[]);
    let denied_now = denial_summaries(latest, None);
    let previous = order.len().checked_sub(2).map(|i| denial_summaries(&members[&order[i]], None)).unwrap_or_default();
    let (still, new): (Vec<DenialSummary>, Vec<DenialSummary>) =
        denied_now.iter().cloned().partition(|d| previous.iter().any(|p| p.same_kind(d)));
    let mut gone: Vec<DenialSummary> = Vec::new();
    for k in order.iter().rev().skip(1) {
        for d in denial_summaries(&members[k], Some(k)) {
            let same = |g: &DenialSummary| g.same_kind(&d);
            if denied_now.iter().any(same) {
                continue;
            }
            match gone.iter_mut().find(|g| same(g)) {
                Some(g) => {
                    g.count += d.count;
                    g.runs += d.runs;
                    g.of += d.of;
                    g.expected |= d.expected;
                }
                None => gone.push(d),
            }
        }
    }
    gone.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.shape.cmp(&b.shape)));
    let mut cache_read_weights: Vec<(String, f64)> = runs
        .iter()
        .filter_map(|v| v.facts.as_ref()?.model_id.clone())
        .map(|m| {
            let w = crate::ledger::cache_read_weight(Some(&m)).0;
            (m, w)
        })
        .collect();
    cache_read_weights.sort_by(|a, b| a.0.cmp(&b.0));
    cache_read_weights.dedup_by(|a, b| a.0 == b.0);
    VersionTable { tests, by, model, rows, new, still, gone, cache_read_weights }
}

/// What changed between two versions of one test, from their first runs.
fn changed_parts(prev: &View, cur: &View) -> Vec<String> {
    if let (Some(a), Some(b)) = (&cur.r.inputs, &prev.r.inputs) {
        let c = a.changed(b);
        return c.into_iter().map(str::to_string).collect();
    }
    if cur.r.inputs.is_some() != prev.r.inputs.is_some() {
        return vec!["ledger v3".into()];
    }
    match (&prev.context, &cur.context) {
        (Some(a), Some(b)) if a != b => vec!["context".into()],
        _ => vec!["test file".into()],
    }
}

/// Denials over `runs`, grouped by tool, shape and reason code, most frequent first.
fn denial_summaries(runs: &[&View], version: Option<&String>) -> Vec<DenialSummary> {
    let of = runs.iter().filter(|v| v.facts.is_some()).count() as u32;
    let mut out: Vec<DenialSummary> = Vec::new();
    for v in runs {
        let Some(f) = &v.facts else { continue };
        let mut seen: Vec<usize> = Vec::new();
        for (i, d) in f.denials.iter().enumerate() {
            let idx = match out
                .iter()
                .position(|s| s.tool == d.tool && s.shape == d.shape && s.reason_code == d.reason_code)
            {
                Some(i) => i,
                None => {
                    out.push(DenialSummary {
                        tool: d.tool.clone(),
                        shape: d.shape.clone(),
                        reason_code: d.reason_code.clone(),
                        reason: d.reason_code.as_deref().map(crate::reasons::describe),
                        count: 0,
                        runs: 0,
                        of,
                        expected: false,
                        last_seen: version.cloned(),
                    });
                    out.len() - 1
                }
            };
            out[idx].count += 1;
            out[idx].expected |= v.expected.get(i).copied().unwrap_or(false);
            if !seen.contains(&idx) {
                seen.push(idx);
                out[idx].runs += 1;
            }
        }
    }
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.shape.cmp(&b.shape)));
    out
}

impl DenialSummary {
    /// Same tool, shape and reason code.
    fn same_kind(&self, o: &DenialSummary) -> bool {
        self.tool == o.tool && self.shape == o.shape && self.reason_code == o.reason_code
    }
}

/// A session log read for the stats: parsed calls (with outcomes and subagents), the
/// workdir (`cwd`) and the JSONL texts (main log, then subagent logs).
pub struct LogRead {
    pub calls: Vec<ToolCall>,
    pub workdir: Option<PathBuf>,
    pub texts: Vec<String>,
}

impl LogRead {
    /// Read and parse a Claude Code session log; `None` when it is gone or unreadable.
    pub fn open(log: &Path) -> Option<LogRead> {
        let texts = crate::ledger::session_texts(log)?;
        let calls = crate::agents::AgentHarness::new()
            .parse_session_file(Some(crate::agents::AgentType::Claude), log)
            .ok()?;
        let workdir = texts[0].lines().find_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            v.get("cwd")?.as_str().map(PathBuf::from)
        });
        Some(LogRead { calls, workdir, texts })
    }

    /// Hash of the skill text the session loaded (the `Base directory for this skill:`
    /// messages, minus that first line, which names the temp workspace); `None` when no
    /// skill was loaded.
    pub fn seen_context(&self) -> Option<String> {
        const MARK: &str = "Base directory for this skill:";
        let mut loaded: Vec<String> = Vec::new();
        for line in self.texts[0].lines().filter(|l| l.contains(MARK)) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            let content = &v["message"]["content"];
            let texts: Vec<&str> = match content {
                serde_json::Value::String(s) => vec![s.as_str()],
                serde_json::Value::Array(a) => a.iter().filter_map(|b| b.get("text").and_then(|t| t.as_str())).collect(),
                _ => Vec::new(),
            };
            for t in texts.into_iter().filter(|t| t.starts_with(MARK)) {
                // Claude Code appends the invocation's `ARGUMENTS:`; they are the agent's.
                let body = t.split_once('\n').map_or("", |(_, rest)| rest);
                let body = body.rfind("\nARGUMENTS: ").map_or(body, |i| &body[..i]);
                loaded.push(body.trim_end().to_string());
            }
        }
        if loaded.is_empty() {
            return None;
        }
        let refs: Vec<&str> = loaded.iter().map(String::as_str).collect();
        Some(crate::ledger::content_hash(&refs, &[]))
    }
}

/// A test's current assertions, for evaluating them on stored session logs.
///
/// Only assertions a session log decides are evaluated: tool and `file_read` /
/// `file_not_read` assertions. `stdout` needs the run's output and `file_changed` /
/// `file_unchanged` / `file_contains` the workspace, which are gone: those keep the run's
/// stored result.
pub struct LogEval {
    test: Test,
    /// The test's resolved `allowed_tools` (test file over config `defaults:`).
    allowed_tools: Vec<String>,
    /// `id:`s of the assertions that keep their stored result.
    stored_ids: Vec<String>,
    /// Some such assertion has no `id:` (its stored result is matched by elimination).
    stored_unnamed: bool,
}

impl LogEval {
    /// Load the test at `path`; `None` when it does not load.
    pub fn load(path: &Path) -> Option<LogEval> {
        let (mut test, opts) = crate::yaml::load_test_with_options(path).ok()?;
        let defaults = path
            .parent()
            .and_then(crate::config::Config::discover)
            .map(|(c, _)| c.defaults)
            .unwrap_or_default();
        let allowed_tools = defaults.merged_with(&opts.run_settings()).allowed_tools.unwrap_or_default();
        let decided = |a: &Assertion| {
            a.stdout.is_none() && a.file_changed.is_none() && a.file_unchanged.is_none() && a.file_contains.is_none()
        };
        let mut stored_ids = Vec::new();
        let mut stored_unnamed = false;
        for a in test.assertions.iter().filter(|a| !decided(a)) {
            match &a.id {
                Some(id) => stored_ids.push(id.clone()),
                None => stored_unnamed = true,
            }
        }
        test.assertions.retain(decided);
        Some(LogEval { test, allowed_tools, stored_ids, stored_unnamed })
    }

    /// The current assertions' results on `log`; `None` when the log cannot be read.
    pub fn on_log(&self, log: &Path, stored: &[AssertionResult]) -> Option<Vec<AssertionResult>> {
        Some(self.on_read(&LogRead::open(log)?, stored))
    }

    /// The results on a read log: evaluated ones, then the stored results of assertions the
    /// log cannot decide.
    pub fn on_read(&self, log: &LogRead, stored: &[AssertionResult]) -> Vec<AssertionResult> {
        let results = crate::yaml::run_yaml_test_for_agent(&self.test, &log.calls, &None, None, log.workdir.as_deref(), None, None);
        let mut out: Vec<AssertionResult> = results
            .into_iter()
            .map(|e| AssertionResult { id: e.id, passed: matches!(e.result, crate::yaml::TestResult::Pass) })
            .collect();
        for s in stored {
            let keep = self.stored_ids.contains(&s.id) || (self.stored_unnamed && !out.iter().any(|o| o.id == s.id));
            if keep && !out.iter().any(|o| o.id == s.id) {
                out.push(s.clone());
            }
        }
        out
    }

    /// Whether the test expects the denied `call` ("expected by test"): a `called: true`
    /// assertion targets it (same tool, matching params) with `outcome: denied`, or with
    /// `outcome: any` while the test's `allowed_tools` cover no part of it (the test denies
    /// it on purpose and records the attempt).
    pub fn expects_denial(&self, call: &ToolCall, workdir: Option<&Path>) -> bool {
        use crate::fluent::OutcomeFilter;
        let allowed = self.allowed_tools.iter().any(|r| crate::steering::shell::rule_matches(r, call, workdir));
        self.test.assertions.iter().any(|a| {
            let outcomes = a.outcome.as_ref().map(|o| o.as_vec()).unwrap_or_default();
            let expects = outcomes.iter().any(|f| matches!(f, OutcomeFilter::Denied))
                || (!allowed && outcomes.iter().any(|f| matches!(f, OutcomeFilter::Any)));
            a.called
                && expects
                && a.tool.as_ref().is_some_and(|t| t.as_vec().iter().any(|n| n.eq_ignore_ascii_case(&call.name)))
                && a.params.as_ref().is_none_or(|p| crate::fluent::params_match_in(p, &call.params, workdir))
        })
    }
}

/// Evaluate the current assertions of the test at `test_path` on a stored session log
/// (`stored`: the run's recorded results, kept for assertions a log cannot decide). `None`
/// when the test does not load or the log is gone.
pub fn reevaluate(test_path: &Path, log: &Path, stored: &[AssertionResult]) -> Option<Vec<AssertionResult>> {
    LogEval::load(test_path)?.on_log(log, stored)
}

/// Ids (from `ids`, the ledger's ids in assertion order) of the test's positive assertions
/// whose params name a file that exists only inside an installed skill. Assertions are
/// matched by `id:`, else by position when the counts agree.
pub fn invocation_proxies(root: &Path, test: &Path, ids: &[String]) -> Vec<String> {
    let path = root.join(test);
    let Ok((t, topts)) = crate::yaml::load_test_with_options(&path) else { return Vec::new() };
    let test_dir = path.parent().unwrap_or(Path::new("/"));
    let fixture = topts.fixture.as_ref().map(|f| test_dir.join(f));
    let skills = crate::evidence::installed_skills(&topts, test_dir, fixture.as_deref());
    if skills.is_empty() {
        return Vec::new();
    }
    // Files outside the installed skills: the fixture minus `.claude/skills`.
    let mut outside: Vec<String> = Vec::new();
    if let Some(fx) = &fixture {
        for e in walkdir::WalkDir::new(fx).into_iter().filter_map(Result::ok) {
            let rel = e.path().strip_prefix(fx).unwrap_or(e.path());
            if e.file_type().is_file() && !rel.starts_with(".claude/skills") {
                outside.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let mut skill_only: Vec<String> = Vec::new();
    for s in &skills {
        for f in s.files() {
            let base = f.rsplit('/').next().unwrap_or(&f).to_string();
            if base.contains('.') && base != "SKILL.md" && !outside.contains(&base) && !skill_only.contains(&base) {
                skill_only.push(base);
            }
        }
    }
    let by_position = t.assertions.len() == ids.len();
    let mut out = Vec::new();
    for (i, a) in t.assertions.iter().enumerate() {
        if !a.called {
            continue;
        }
        let id = match (&a.id, by_position) {
            (Some(id), _) => id.clone(),
            (None, true) => ids[i].clone(),
            (None, false) => continue,
        };
        let mut texts: Vec<&str> = Vec::new();
        for m in [&a.params, &a.first_call_params, &a.last_call_params].into_iter().flatten() {
            texts.extend(m.values().map(String::as_str));
        }
        for m in a.nth_call_params.iter().flat_map(|n| n.values()) {
            texts.extend(m.values().map(String::as_str));
        }
        texts.extend(a.file_read.as_deref());
        texts.extend(a.file_changed.as_deref());
        let hit = texts.iter().any(|t| {
            let plain = t.replace('\\', "");
            skill_only.iter().any(|f| crate::evidence::mentions(&plain, f, false))
        });
        if hit && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// The version tables, then the discrimination table.
pub fn render_text(report: &StatsReport, cfg: &StatsConfig) -> String {
    let mut s = String::new();
    for t in &report.versions {
        s.push_str(&render_versions(t));
        s.push('\n');
    }
    s.push_str(&render_discrimination(&report.tests, cfg));
    s
}

fn f1(x: Option<f64>) -> String {
    x.map(|x| format!("{x:.1}")).unwrap_or_else(|| "-".into())
}

fn denial_label(d: &DenialSummary) -> String {
    let shape = if d.shape.is_empty() { String::new() } else { format!(" {}", d.shape) };
    let reason = d.reason_code.as_deref().map(|c| format!("  [{}]", crate::reasons::describe(c))).unwrap_or_default();
    let expected = if d.expected { "  (expected by test)" } else { "" };
    format!("{}{shape}{reason}{expected}", d.tool)
}

/// One version table.
pub fn render_versions(t: &VersionTable) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let model = t.model.as_deref().unwrap_or("default");
    match t.by {
        By::Test => {
            let _ = writeln!(s, "{} ({model})", t.tests.first().map(|p| p.display().to_string()).unwrap_or_default());
        }
        By::Context => {
            let names: Vec<String> = t.tests.iter().map(|p| p.display().to_string()).collect();
            let _ = writeln!(s, "context shared by {} ({model})", names.join(", "));
        }
    }
    let vw = t.rows.iter().map(|r| r.version.len()).max().unwrap_or(0).max(8);
    let cw = t.rows.iter().map(|r| r.changed.join(",").len()).max().unwrap_or(0).max(7);
    let _ = writeln!(
        s,
        "  {:<vw$}  {:<cw$}  {:>4}  {:>5}  {:>5}  {:>6}  {:>7}  {:>4}  wtok/run",
        "version", "changed", "runs", "pass", "calls", "denied", "errored", "API"
    );
    let mut any_stored = false;
    for r in &t.rows {
        let changed = if r.changed.is_empty() { "-".to_string() } else { r.changed.join(",") };
        let mut pass = r.pass.to_string();
        if r.stored > 0 {
            pass.push('*');
            any_stored = true;
        }
        let wtok = match (r.wtok, r.wtok_change) {
            (Some(w), Some(c)) => format!("{}  ({:+.0}%)", crate::run::plan::fmt_tokens(w.round() as u64), c * 100.0),
            (Some(w), None) => crate::run::plan::fmt_tokens(w.round() as u64),
            (None, _) => "-".into(),
        };
        let _ = writeln!(
            s,
            "  {:<vw$}  {:<cw$}  {:>4}  {:>5}  {:>5}  {:>6}  {:>7}  {:>4}  {}",
            r.version,
            changed,
            r.runs,
            pass,
            f1(r.calls),
            f1(r.denied),
            f1(r.errored),
            f1(r.api_calls),
            wtok
        );
    }
    let latest = t.rows.last().map(|r| r.version.as_str()).unwrap_or("");
    let previous = t.rows.len().checked_sub(2).map(|i| t.rows[i].version.as_str());
    let new_head = if previous.is_some() { "denied, new:" } else { "denied:" };
    for (i, d) in t.new.iter().enumerate() {
        let head = if i == 0 { new_head } else { "" };
        let _ = writeln!(s, "  {head:<14} {}/{} runs  {}", d.runs, d.of, denial_label(d));
    }
    for (i, d) in t.still.iter().enumerate() {
        let head = if i == 0 { "denied, still:" } else { "" };
        let _ = writeln!(s, "  {head:<14} {}/{} runs  {}", d.runs, d.of, denial_label(d));
    }
    for (i, d) in t.gone.iter().enumerate() {
        let head = if i == 0 { "gone:" } else { "" };
        let last = d.last_seen.as_deref().map(|v| format!("  (last in {v})")).unwrap_or_default();
        let _ = writeln!(s, "  {head:<14} {}x {}{last}", d.count, denial_label(d));
    }
    if t.new.is_empty() && t.still.is_empty() && !t.rows.is_empty() {
        let _ = writeln!(s, "  {:<14} none in {latest}", "denied:");
    }
    let mut notes = Vec::new();
    if any_stored {
        notes.push("* stored results (session log gone); other runs: current assertions evaluated on the log".to_string());
    }
    if t.rows.iter().any(|r| r.version.starts_with('~')) {
        notes.push("~ hash of the skill text loaded in the session log (records before ledger v3)".to_string());
    }
    if let Some(p) = previous.filter(|_| !(t.new.is_empty() && t.still.is_empty() && t.gone.is_empty())) {
        notes.push(format!(
            "denials by tool, shape and reason: new = in {latest}, not in {p}; still = in both; gone = in an earlier version, not in {latest}"
        ));
    }
    if !t.cache_read_weights.is_empty() {
        let w: Vec<String> = t.cache_read_weights.iter().map(|(m, w)| format!("×{w} at {m}")).collect();
        notes.push(format!(
            "wtok: weighted tokens (input 1, cache read {}, cache write 1.25 5m / 2 1h, output 5)",
            w.join(", ")
        ));
    }
    for n in notes {
        let _ = writeln!(s, "  {n}");
    }
    s
}

/// The discrimination table.
pub fn render_discrimination(stats: &[TestStats], cfg: &StatsConfig) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    if stats.is_empty() {
        let _ = writeln!(s, "discrimination: no as-is / without-context runs in the ledger yet");
        return s;
    }
    let _ = writeln!(
        s,
        "discrimination (as-is vs --without-context, same steering; min_gap {}, min_runs {}, max_p {}):",
        cfg.min_gap, cfg.min_runs, cfg.max_p
    );
    for t in stats {
        let _ = writeln!(
            s,
            "  {}  (steering {}, model {}, {})",
            t.test.display(),
            t.steering_hash,
            t.model.as_deref().unwrap_or("default"),
            n_phrase(t.as_is_runs, t.without_context_runs)
        );
        let mut line = format!("    as-is {} on current steering", t.as_is_recent);
        if t.as_is_runs as usize > t.as_is_recent.runs as usize {
            line.push_str(&format!(" (last {})", t.as_is_recent.runs));
        }
        if t.flaky {
            line.push_str("  FLAKY");
        }
        if t.skill_invoked.runs > 0 {
            line.push_str(&format!("; skill invoked {}", t.skill_invoked));
        }
        let _ = writeln!(s, "{line}");
        let w = t.assertions.iter().map(|a| a.id.chars().count()).max().unwrap_or(0).max(9);
        let _ = writeln!(s, "    {:<w$}  {:>6}  {:>7}  {:>4}  label", "assertion", "as-is", "without", "p");
        for a in &t.assertions {
            let labels: Vec<&str> = a.labels.iter().map(|l| l.name()).collect();
            let _ = writeln!(
                s,
                "    {:<w$}  {:>6}  {:>7}  {:>4}  {}",
                a.id,
                a.as_is.to_string(),
                a.without_context.to_string(),
                a.p.map(|p| format!("{p:.2}")).unwrap_or_else(|| "-".into()),
                labels.join(", ")
            );
        }
    }
    s.push('\n');
    s.push_str(&legend(stats.iter().flat_map(|t| t.assertions.iter().flat_map(|a| a.labels.iter().copied()))));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::AssertionResult;

    fn rec(test: &str, arm: Arm, hash: &str, results: &[(&str, bool)]) -> RunRecord {
        RunRecord {
            v: 1,
            ts: 0,
            source: "run".into(),
            test_path: test.into(),
            test_name: "t".into(),
            arm,
            steering_hash: hash.into(),
            model: Some("sonnet".into()),
            session_log: None,
            passed: results.iter().all(|r| r.1),
            assertions: results.iter().map(|(id, p)| AssertionResult { id: id.to_string(), passed: *p }).collect(),
            skill_invoked: Some(true),
            skills_invoked: vec![],
            tokens: None,
            usage: None,
            input_hash: None,
            inputs: None,
            facts: None,
            truncated: false,
        }
    }

    fn t(p: u32, r: u32) -> Tally {
        Tally { passed: p, runs: r }
    }

    /// Two runs per arm suffice and a single-run gap counts.
    fn lax() -> StatsConfig {
        StatsConfig { min_runs: 2, max_p: 1.0, ..Default::default() }
    }

    #[test]
    fn labels() {
        let c = lax();
        assert_eq!(measured_label(t(2, 2), t(0, 2), &c), Label::Discriminates);
        assert_eq!(measured_label(t(2, 2), t(2, 2), &c), Label::Guard);
        assert_eq!(measured_label(t(0, 2), t(0, 3), &c), Label::FailsInBoth);
        assert_eq!(measured_label(t(2, 3), t(1, 2), &c), Label::NoGap);
        assert_eq!(measured_label(t(2, 2), t(0, 1), &c), Label::InsufficientData);
        assert_eq!(measured_label(t(2, 2), t(0, 0), &c), Label::InsufficientData);
    }

    #[test]
    fn defaults_do_not_call_a_single_flip_a_change() {
        let c = StatsConfig::default();
        assert_eq!((c.min_runs, c.max_p), (3, 0.2));
        // Two runs per arm: never enough.
        assert_eq!(measured_label(t(2, 2), t(0, 2), &c), Label::InsufficientData);
        assert_eq!(measured_label(t(1, 2), t(0, 2), &c), Label::InsufficientData);
        // Three runs: a gap of two or more runs counts (3/3 vs 1/3, p = 0.4); one run is
        // below min_gap anyway.
        assert_eq!(measured_label(t(3, 3), t(1, 3), &c), Label::Discriminates);
        assert_eq!(measured_label(t(1, 3), t(0, 3), &c), Label::NoGap);
        assert_eq!(measured_label(t(3, 3), t(0, 3), &c), Label::Discriminates);
        // A single-run gap counts when p is small enough.
        let one = StatsConfig { min_runs: 1, min_gap: 0.5, max_p: 0.2, last: 10 };
        assert_eq!(measured_label(t(1, 1), t(0, 1), &one), Label::InsufficientData);
        assert_eq!(measured_label(t(1, 1), t(0, 1), &StatsConfig { max_p: 1.0, ..one }), Label::Discriminates);
    }

    #[test]
    fn fisher_exact() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(fisher_p(t(3, 3), t(0, 3)), 0.1));
        assert!(close(fisher_p(t(2, 2), t(0, 2)), 1.0 / 3.0));
        assert!(close(fisher_p(t(1, 1), t(0, 1)), 1.0));
        assert!(close(fisher_p(t(3, 3), t(3, 3)), 1.0));
        // R: fisher.test(matrix(c(5,0,1,4),2))$p.value == 0.04761905
        assert!(close(fisher_p(t(5, 5), t(1, 5)), 0.047619047619047616), "{}", fisher_p(t(5, 5), t(1, 5)));
        // R: fisher.test(matrix(c(8,2,1,5),2))$p.value == 0.03496503
        assert!((fisher_p(t(8, 10), t(1, 6)) - 0.034965035).abs() < 1e-6, "{}", fisher_p(t(8, 10), t(1, 6)));
        assert_eq!(fisher_p(t(0, 0), t(1, 1)), 1.0);
        assert_eq!(n_phrase(3, 3), "n=3/arm, low n");
        assert_eq!(n_phrase(5, 5), "n=5/arm");
        assert_eq!(n_phrase(6, 4), "n=6 vs 4, low n");
    }

    #[test]
    fn label_json_and_legend() {
        let v = serde_json::to_value(Label::Guard).unwrap();
        assert_eq!(v["name"], "guard");
        assert_eq!(v["why"], Label::Guard.why());
        let back: Label = serde_json::from_value(v).unwrap();
        assert_eq!(back, Label::Guard);
        let bare: Label = serde_json::from_str("\"no gap\"").unwrap();
        assert_eq!(bare, Label::NoGap);
        let l = legend([Label::Guard, Label::Discriminates, Label::Guard]);
        assert!(l.contains("guard") && l.contains("discriminates") && !l.contains("no gap"), "{l}");
        assert_eq!(l.lines().count(), 3);
        assert!(legend([]).is_empty());
    }

    /// The label table in `docs/yaml-api.md` lists exactly [`Label::ALL`] with their `why()`.
    #[test]
    fn docs_label_table_matches_the_enum() {
        let doc = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/yaml-api.md")).unwrap();
        let mut lines = doc.lines().skip_while(|l| !l.starts_with("| Label | Meaning |")).skip(2);
        let mut rows: Vec<(String, String)> = Vec::new();
        for l in lines.by_ref() {
            let Some(inner) = l.strip_prefix("| ").and_then(|l| l.strip_suffix(" |")) else { break };
            let (name, why) = inner.split_once(" | ").expect("two columns");
            rows.push((name.trim_matches('`').to_string(), why.to_string()));
        }
        let want: Vec<(String, String)> = Label::ALL.iter().map(|l| (l.name().to_string(), l.why().to_string())).collect();
        assert_eq!(rows, want);
    }

    #[test]
    fn groups_by_latest_steering() {
        let x = "tests/x.aptitude.yaml";
        let records = vec![
            rec(x, Arm::AsIs, "old", &[("a", false), ("g", true)]),
            rec(x, Arm::AsIs, "new", &[("a", true), ("g", true)]),
            rec(x, Arm::WithoutContext, "new", &[("a", false), ("g", true)]),
            rec(x, Arm::Variant { item_id: "i".into() }, "new", &[("a", false), ("g", false)]),
            rec(x, Arm::AsIs, "new", &[("a", false), ("g", true)]),
            rec(x, Arm::WithoutContext, "new", &[("a", false), ("g", true)]),
            rec("tests/other.aptitude.yaml", Arm::AsIs, "h", &[("z", true)]),
        ];
        let d = tempfile::tempdir().unwrap();
        let all = compute(d.path(), &records, None, &lax());
        assert_eq!(all.len(), 2);
        let only = compute(d.path(), &records, Some(&[PathBuf::from(x)]), &lax());
        assert_eq!(only.len(), 1);
        let s = &only[0];
        assert_eq!(s.steering_hash, "new");
        assert_eq!(s.as_is_recent, Tally { passed: 1, runs: 2 });
        assert_eq!((s.as_is_runs, s.without_context_runs), (2, 2));
        assert!(s.flaky);
        let a = &s.assertions[0];
        assert_eq!((a.as_is, a.without_context), (Tally { passed: 1, runs: 2 }, Tally { passed: 0, runs: 2 }));
        assert_eq!(a.labels, [Label::Discriminates]);
        assert_eq!(s.assertions[1].labels, [Label::Guard]);
        let text = render_discrimination(&only, &lax());
        assert!(text.contains("FLAKY") && text.contains("discriminates") && text.contains("1/2"), "{text}");
        assert!(text.contains("n=2/arm, low n") && text.contains("1.00"), "{text}");
        // The legend lists only the labels that appear.
        assert!(text.contains("  labels:\n") && text.contains(Label::Guard.why()), "{text}");
        assert!(!text.contains(Label::NoGap.why()), "{text}");
        let json = serde_json::to_value(&only).unwrap();
        assert_eq!(json[0]["assertions"][0]["labels"][0]["name"], "discriminates");
        // The default thresholds call 1/2 vs 0/2 insufficient.
        let strict = compute(d.path(), &records, Some(&[PathBuf::from(x)]), &StatsConfig::default());
        assert_eq!(strict[0].assertions[0].labels, [Label::InsufficientData]);
    }

    fn rec3(test: &str, context: &str, results: &[(&str, bool)], log: Option<PathBuf>) -> RunRecord {
        let inputs = crate::ledger::Inputs {
            prompt: "p".into(),
            fixture: "f".into(),
            context: context.into(),
            settings: "s".into(),
        };
        let mut r = rec(test, Arm::AsIs, "old", results);
        r.v = crate::ledger::VERSION;
        r.input_hash = Some(inputs.hash());
        r.inputs = Some(inputs);
        r.session_log = log;
        r
    }

    #[test]
    fn versions_without_logs_use_stored_results() {
        let x = "tests/x.aptitude.yaml";
        let records = vec![
            rec(x, Arm::AsIs, "v1", &[("a", true)]),
            rec(x, Arm::AsIs, "v2", &[("a", false)]),
            rec(x, Arm::AsIs, "v2", &[("a", true)]),
            rec(x, Arm::WithoutContext, "v2", &[("a", false)]),
            rec(x, Arm::AsIs, "v3", &[("a", true)]),
        ];
        let d = tempfile::tempdir().unwrap();
        let r = report(d.path(), &records, None, &lax(), By::Test);
        assert_eq!(r.tests[0].steering_hash, "v3");
        assert_eq!(r.tests[0].as_is_recent, t(1, 1));
        let v = &r.versions[0];
        let rows: Vec<(&str, u32, Tally, u32)> = v.rows.iter().map(|r| (r.version.as_str(), r.runs, r.pass, r.stored)).collect();
        assert_eq!(rows, [("v1", 1, t(1, 1), 1), ("v2", 2, t(1, 2), 2), ("v3", 1, t(1, 1), 1)]);
        assert_eq!(v.rows[1].changed, ["test file"]);
        assert_eq!((v.rows[0].calls, v.rows[0].wtok), (None, None));
        let text = render_text(&r, &lax());
        assert!(text.contains("tests/x.aptitude.yaml (sonnet)") && text.contains("1/2*"), "{text}");
        assert!(text.contains("* stored results (session log gone)"), "{text}");
        assert!(text.contains("as-is 1/1 on current steering;") && !text.contains("earlier"), "{text}");
    }

    /// The closed loop: a denial found, the context fixed, before/after from the ledger
    /// alone. Pass is the current assertions evaluated on each log (the earlier run was
    /// recorded before `no-status-denied` existed).
    #[test]
    fn versions_reevaluate_logs_and_track_denials() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let x = "tests/x.aptitude.yaml";
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join(x),
            "name: x\nprompt: p\nallowed_tools: ['Bash(python3 *r.py status*)']\nassertions:\n  - {id: registers, tool: Bash, params: {command: 'r\\.py add'}, outcome: any}\n  - {id: checks, tool: Bash, params: {command: status}, outcome: any}\n  - {id: no-status-denied, tool: Bash, called: false, params: {command: status}, outcome: denied}\n",
        )
        .unwrap();
        let log1 = root.join("logs/1.jsonl");
        crate::ledger::test_log::write(
            &log1,
            "/w",
            &[
                ("Bash", serde_json::json!({"command": "SKILL_DIR=/w/s; python3 $SKILL_DIR/r.py status"}), "denied:bashMiss:assigned-variable"),
                ("Bash", serde_json::json!({"command": "python3 /w/s/r.py add --at '2027-03-01 09:00' lease"}), "denied:bashMiss:no-rule-match"),
            ],
        );
        let log2 = root.join("logs/2.jsonl");
        crate::ledger::test_log::write(
            &log2,
            "/w",
            &[
                ("Bash", serde_json::json!({"command": "python3 /w/s/r.py status"}), "ok"),
                ("Bash", serde_json::json!({"command": "python3 /w/s/r.py add --at x lease"}), "denied:bashMiss:no-rule-match"),
                ("Bash", serde_json::json!({"command": "python3 /w/s/r.py list"}), "denied:bashMiss:no-rule-match"),
            ],
        );
        let records = vec![rec3(x, "c1", &[("registers", true)], Some(log1)), rec3(x, "c2", &[("registers", true)], Some(log2))];
        let r = report(root, &records, None, &lax(), By::Test);
        let v = &r.versions[0];
        assert_eq!(v.rows.len(), 2);
        assert_eq!((v.rows[0].pass, v.rows[0].stored), (t(0, 1), 0), "re-evaluated: the status call was denied");
        assert_eq!((v.rows[1].pass, v.rows[1].changed.clone()), (t(1, 1), vec!["context".to_string()]));
        assert_eq!((v.rows[0].calls, v.rows[0].denied, v.rows[1].denied, v.rows[1].api_calls), (Some(2.0), Some(2.0), Some(2.0), Some(3.0)));
        // Usage backfilled from the log, cache reads at Sonnet 5.5's 0.05: 3 × (100 + 50 + 50).
        assert_eq!(v.rows[1].wtok, Some(600.0));
        assert_eq!(v.cache_read_weights, [("claude-sonnet-5-5".to_string(), 0.05)]);
        // `r.py add`: denied in both versions, expected (outcome: any, not in allowed_tools).
        let still = &v.still[0];
        assert_eq!((still.shape.as_str(), still.runs, still.of, still.expected), ("r.py add", 1, 1, true));
        assert_eq!((still.reason_code.as_deref(), still.reason.as_deref()), (Some("bashMiss:no-rule-match"), Some("no allow rule matched")));
        // `r.py list`: first denied in the latest version.
        assert_eq!(v.new.iter().map(|d| (d.shape.as_str(), d.expected)).collect::<Vec<_>>(), [("r.py list", false)]);
        // `r.py status`: `checks` asserts it with outcome: any, but allowed_tools cover it, so
        // its denial was not on purpose.
        let gone = &v.gone[0];
        assert_eq!((gone.shape.as_str(), gone.count, gone.expected), ("r.py status, variable set", 1, false));
        assert_eq!(gone.last_seen.as_deref(), Some(v.rows[0].version.as_str()));
        let text = render_versions(v);
        assert!(text.contains("denied, new:   1/1 runs  Bash r.py list  [no allow rule matched]\n"), "{text}");
        assert!(text.contains("denied, still: 1/1 runs  Bash r.py add  [no allow rule matched]  (expected by test)"), "{text}");
        assert!(text.contains("gone:          1x Bash r.py status, variable set  [sets a variable]  (last in"), "{text}");
        assert!(!text.contains("bashMiss"), "codes only in --json: {text}");
        assert!(!text.contains("lease") && !text.contains("2027"), "no arguments: {text}");
        // The discrimination section sees the re-evaluated results too.
        assert_eq!(r.tests[0].assertions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["registers", "checks", "no-status-denied"]);
    }

    #[test]
    fn by_context_pools_tests_sharing_a_context_hash() {
        let (x, y, z) = ("tests/x.aptitude.yaml", "tests/y.aptitude.yaml", "tests/z.aptitude.yaml");
        let records = vec![
            rec3(x, "c1", &[("a", false)], None),
            rec3(y, "c1", &[("a", false)], None),
            rec3(z, "c9", &[("a", true)], None),
            rec3(x, "c2", &[("a", true)], None),
            rec3(y, "c2", &[("a", true)], None),
            rec3(y, "c2", &[("a", false)], None),
        ];
        let d = tempfile::tempdir().unwrap();
        let r = report(d.path(), &records, None, &lax(), By::Context);
        assert_eq!(r.versions.len(), 2);
        let pooled = &r.versions[0];
        assert_eq!(pooled.tests, [PathBuf::from(x), PathBuf::from(y)]);
        let rows: Vec<(&str, u32, Tally)> = pooled.rows.iter().map(|r| (r.version.as_str(), r.runs, r.pass)).collect();
        assert_eq!(rows, [("c1", 2, t(0, 2)), ("c2", 3, t(2, 3))]);
        assert_eq!(pooled.rows[1].changed, ["context"]);
        assert_eq!(r.versions[1].tests, [PathBuf::from(z)]);
        let text = render_text(&r, &lax());
        assert!(text.contains("context shared by tests/x.aptitude.yaml, tests/y.aptitude.yaml (sonnet)"), "{text}");
        // Per test (the default), each test has its own table.
        assert_eq!(report(d.path(), &records, None, &lax(), By::Test).versions.len(), 3);
    }

    #[test]
    fn invocation_proxy_is_static() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("skills/s/scripts")).unwrap();
        std::fs::write(root.join("skills/s/SKILL.md"), "---\nname: s\n---\n").unwrap();
        std::fs::write(root.join("skills/s/scripts/terminus.py"), "").unwrap();
        std::fs::write(root.join("skills/s/scripts/common.py"), "").unwrap();
        std::fs::create_dir_all(root.join("tests/s/fixture")).unwrap();
        std::fs::write(root.join("tests/s/fixture/common.py"), "").unwrap();
        std::fs::write(
            root.join("tests/s/t.aptitude.yaml"),
            "name: t\nprompt: p\nfixture: fixture\ncontext:\n  - { path: .claude/skills/s, from: ../../skills/s }\nassertions:\n  - id: runs-it\n    tool: Bash\n    params: { command: \"terminus\\\\.py.*--tz\" }\n  - id: never\n    tool: Bash\n    called: false\n    params: { command: \"terminus\\\\.py\" }\n  - id: common\n    tool: Bash\n    params: { command: \"common\\\\.py\" }\n",
        )
        .unwrap();
        let ids: Vec<String> = ["runs-it", "never", "common"].iter().map(|s| s.to_string()).collect();
        assert_eq!(invocation_proxies(root, Path::new("tests/s/t.aptitude.yaml"), &ids), ["runs-it"]);
    }

    #[test]
    fn config_loads() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".aptitude.yaml");
        std::fs::write(&p, "stats: { min_gap: 0.3 }\ncheck: { trigger_siblings: false }\n").unwrap();
        let c = StatsConfig::load(Some(&p)).unwrap();
        assert_eq!((c.min_gap, c.min_runs, c.max_p, c.last), (0.3, 3, 0.2, 10));
        std::fs::write(&p, "stats: { min_gap: 3 }\n").unwrap();
        assert!(StatsConfig::load(Some(&p)).is_err());
        std::fs::write(&p, "stats: { max_p: 0.05, min_runs: 5 }\n").unwrap();
        let c = StatsConfig::load(Some(&p)).unwrap();
        assert_eq!((c.max_p, c.min_runs), (0.05, 5));
        std::fs::write(&p, "stats: { max_p: 2 }\n").unwrap();
        assert!(StatsConfig::load(Some(&p)).is_err());
    }
}
