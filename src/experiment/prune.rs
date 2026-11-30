//! `aptitude prune` for a single steering item: mutation testing for steering.
//!
//! For every aptitude test covering the item's source file, three run kinds are compared:
//!
//! - **base**: the test as-is;
//! - **without**: the test with its `context:` stripped (`--without-context`);
//! - **variant**: the test with only the item removed.
//!
//! A test can vouch for an item only if it is *sensitive*: it reliably passes as-is and
//! reliably fails without its steering. The item is [`Verdict::Needed`] when a sensitive
//! test regresses in the variant, and [`Verdict::NoChangeDetected`] (never "not needed")
//! when no sensitive test does. See `docs/design/steering-lint.md` section 7.
//!
//! Results are cached per run kind in `.aptitude/cache/prune.json` at the repo root, keyed
//! by the test, the model, a hash of everything the workspace receives (the test file, the
//! whole fixture tree, `context:` sources, symlinks followed) and the resolved run settings,
//! plus, for the variant, the removed item's source, line range and text. A rerun (or a
//! higher `--runs`) only runs what is missing.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::agents::AgentOptions;
use crate::config::{Config, RunSettings};
use crate::execute::{execute_test_with_options, RunOptions};
use crate::lint::diagnostic::Edit;
use crate::report::TestReport;
use crate::steering::{fnv1a32, Item, Load, SourceKind, SteeringModel, TestRef};
use crate::workspace::Transform;
use crate::yaml::{ContextEntry, Test, TestOptions};

use super::{coverage, edit};

/// Repo-relative path of the prune cache.
pub const CACHE_PATH: &str = ".aptitude/cache/prune.json";

/// Max agent runs in flight at once within one test.
const PARALLEL_RUNS: usize = 2;

// ---------------------------------------------------------------------------
// Running tests
// ---------------------------------------------------------------------------

/// Which arm of the experiment a run belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    /// The test as-is.
    Base,
    /// The test with its `context:` stripped.
    Without,
    /// The test with the item removed.
    Variant,
}

/// One agent run to perform.
pub struct RunJob<'a> {
    pub test: &'a Test,
    pub test_opts: &'a TestOptions,
    /// Absolute path of the test file.
    pub test_path: &'a Path,
    pub kind: RunKind,
    /// Workspace transforms for the variant (empty otherwise).
    pub extra_transforms: &'a [Transform],
    /// `--model` override.
    pub model: Option<&'a str>,
}

/// Executes one test run. [`LiveRunner`] runs the agent; unit tests inject a stub.
pub trait Runner: Sync {
    fn run(&self, job: &RunJob) -> Result<TestReport>;
}

/// Runs the agent through [`execute_test_with_options`].
pub struct LiveRunner {
    /// Runner config (`defaults:`, `test_pattern`, `exclude`).
    pub config: Config,
}

impl Runner for LiveRunner {
    fn run(&self, job: &RunJob) -> Result<TestReport> {
        let mut opts = RunOptions::new();
        opts.config = self.config.clone();
        opts.cli.model = job.model.map(str::to_string);
        opts.without_context = job.kind == RunKind::Without;
        opts.extra_transforms = job.extra_transforms.to_vec();
        execute_test_with_options(job.test, job.test_opts, job.test_path, &opts)
    }
}

// ---------------------------------------------------------------------------
// Run records and the cache
// ---------------------------------------------------------------------------

/// One assertion's result in one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    pub id: String,
    pub passed: bool,
}

/// The cached result of one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Every assertion passed.
    pub passed: bool,
    pub assertions: Vec<AssertionResult>,
    /// Session tokens (deduplicated by message id), when the log was readable.
    pub tokens: Option<u64>,
}

impl RunRecord {
    /// Summarize a report (reads its session log for the token count).
    pub fn from_report(report: &TestReport) -> Self {
        let tokens = report
            .session_log_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|log| crate::trigger::session_tokens(&log));
        RunRecord {
            passed: report.passed(),
            assertions: report
                .assertions
                .iter()
                .map(|a| AssertionResult { id: a.id.clone(), passed: a.passed })
                .collect(),
            tokens,
        }
    }

    fn assertion_passed(&self, id: &str) -> bool {
        self.assertions.iter().any(|a| a.id == id && a.passed)
    }
}

/// One cache entry: all runs of one (test, model, steering, kind).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub test: PathBuf,
    pub kind: String,
    pub runs: Vec<RunRecord>,
}

/// The prune result cache. `path: None` keeps it in memory only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    pub version: u32,
    pub entries: BTreeMap<String, CacheEntry>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Cache {
    /// Load the cache at `path`; a missing or unreadable file gives an empty cache.
    pub fn load(path: Option<&Path>) -> Self {
        let mut cache: Cache = path
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(|c: &Cache| c.version == 1)
            .unwrap_or_default();
        cache.version = 1;
        cache.path = path.map(Path::to_path_buf);
        cache
    }

    /// Write the cache back (no-op for an in-memory cache).
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Failed to create {}", dir.display()))?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)? + "\n")
            .with_context(|| format!("Failed to write {}", path.display()))
    }

    /// Cached runs for `key`.
    pub fn runs(&self, key: &str) -> &[RunRecord] {
        self.entries.get(key).map(|e| e.runs.as_slice()).unwrap_or(&[])
    }
}

/// Cache key: fnv1a32 (8 hex chars) of the test path, the model and the steering hash of
/// the run kind (`base:<h>`, `without:<h>`, `variant:<h>:<item text hash>`).
pub fn cache_key(test_path: &Path, model: &str, kind_hash: &str) -> String {
    let s = format!("{}\0{}\0{}", test_path.display(), model, kind_hash);
    format!("{:08x}", fnv1a32(s.as_bytes()))
}

/// The steering-content part of a cache key for `kind`. `steering` is
/// [`steering_hash`] of the test; `item` is [`item_key`] of the removed item (variant only).
pub fn kind_hash(kind: RunKind, steering: u32, item: &str) -> String {
    match kind {
        RunKind::Base => format!("base:{steering:08x}"),
        RunKind::Without => format!("without:{steering:08x}"),
        RunKind::Variant => format!("variant:{steering:08x}:{:08x}", fnv1a32(item.as_bytes())),
    }
}

/// What identifies a removed item in a variant key: its source path, line range and text
/// (two identical bullets in different files, or at different lines, are different variants).
pub fn item_key(item: &Item) -> String {
    format!("{}:{}-{}\0{}", item.source.display(), item.lines.0, item.lines.1, item.text)
}

/// The run settings a test's runs get, resolved exactly as `execute` does: config
/// `defaults:` < the test file < the CLI (`--model` only, for prune).
pub fn resolved_settings(config: &Config, test_opts: &TestOptions, model: Option<&str>) -> AgentOptions {
    let cli = RunSettings { model: model.map(str::to_string), ..RunSettings::default() };
    RunSettings::resolve(&config.defaults, &test_opts.run_settings(), &cli)
}

/// Hash of everything that decides what a test's runs see: the test file itself, the whole
/// fixture tree, the contents of every `context:` source (`from:` files or directories,
/// fixture paths, and `without:` replacements), and the resolved run `settings`. Symlinks
/// are followed, as the workspace copy does; missing paths hash as absent.
pub fn steering_hash(test_path: &Path, test_opts: &TestOptions, settings: &AgentOptions) -> u32 {
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    let mut buf: Vec<u8> = Vec::new();
    buf.extend_from_slice(format!("settings:{settings:?}").as_bytes());
    buf.push(0);
    let mut add = |label: &str, p: &Path| {
        buf.extend_from_slice(label.as_bytes());
        buf.push(0);
        hash_path_into(p, &mut buf);
    };
    add("test", test_path);
    let fixture = test_opts.fixture.as_ref().map(|f| test_dir.join(f));
    if let Some(fx) = &fixture {
        add("fixture", fx);
    }
    for entry in &test_opts.context {
        match entry {
            ContextEntry::From { path, from } => add(&format!("from:{}", path.display()), &test_dir.join(from)),
            ContextEntry::Path(p) => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", p.display()), &fx.join(p));
                }
            }
            ContextEntry::Replace { path, without } => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", path.display()), &fx.join(path));
                }
                add("without", &test_dir.join(without));
            }
        }
    }
    fnv1a32(&buf)
}

fn hash_path_into(p: &Path, buf: &mut Vec<u8>) {
    if p.is_file() {
        buf.extend_from_slice(&std::fs::read(p).unwrap_or_default());
    } else if p.is_dir() {
        let mut files: Vec<PathBuf> = walkdir::WalkDir::new(p)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        files.sort();
        for f in files {
            buf.extend_from_slice(f.strip_prefix(p).unwrap_or(&f).to_string_lossy().as_bytes());
            buf.push(0);
            buf.extend_from_slice(&std::fs::read(&f).unwrap_or_default());
            buf.push(0);
        }
    } else {
        buf.extend_from_slice(b"<absent>");
    }
    buf.push(0);
}

// ---------------------------------------------------------------------------
// Verdict logic (pure)
// ---------------------------------------------------------------------------

/// `passed` of `runs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub passed: u32,
    pub runs: u32,
}

impl Count {
    fn of(records: &[RunRecord]) -> Self {
        Count { passed: records.iter().filter(|r| r.passed).count() as u32, runs: records.len() as u32 }
    }

    fn of_assertion(records: &[RunRecord], id: &str) -> Self {
        Count {
            passed: records.iter().filter(|r| r.assertion_passed(id)).count() as u32,
            runs: records.len() as u32,
        }
    }
}

impl std::fmt::Display for Count {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.passed, self.runs)
    }
}

/// Whether a test can vouch for steering, from its base and without-context runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sensitivity {
    Sensitive,
    /// The test does not pass reliably as-is.
    FlakyBase(Count),
    /// The test still passes without its steering.
    Undetected(Count),
}

/// Base must pass at least `ceil(0.8 n)` of `n` runs (`n - 1` for `3 <= n <= 5`, all of
/// them for `n < 3`).
pub fn base_reliable(base: Count) -> bool {
    let n = base.runs;
    let need = match n {
        0 => return false,
        1 | 2 => n,
        3..=5 => n - 1,
        _ => (4 * n).div_ceil(5),
    };
    base.passed >= need
}

/// Without-context must fail at least `max(2, ceil(0.5 n))` of `n` runs (all of them for
/// `n < 3`, where 2 is out of reach or all).
pub fn without_detects(without: Count) -> bool {
    let n = without.runs;
    let failed = n - without.passed;
    n > 0 && failed >= 2.max(n.div_ceil(2)).min(n)
}

/// A test is sensitive iff [`base_reliable`] and [`without_detects`].
pub fn sensitivity(base: Count, without: Count) -> Sensitivity {
    if !base_reliable(base) {
        return Sensitivity::FlakyBase(base);
    }
    let detects = without_detects(without);
    if detects {
        Sensitivity::Sensitive
    } else {
        Sensitivity::Undetected(without)
    }
}

/// Base vs. variant pass counts of one assertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionCompare {
    pub id: String,
    pub base: Count,
    pub variant: Count,
    pub regressed: bool,
}

/// Compare per-assertion pass counts. An assertion regresses when its variant passes fall
/// below base passes minus a tolerance: 0 when base passed every run, else 1. Assertion ids
/// come from the base runs, in first-seen order.
pub fn compare(base: &[RunRecord], variant: &[RunRecord]) -> Vec<AssertionCompare> {
    let mut ids: Vec<&str> = Vec::new();
    for r in base.iter().chain(variant) {
        for a in &r.assertions {
            if !ids.contains(&a.id.as_str()) {
                ids.push(&a.id);
            }
        }
    }
    ids.into_iter()
        .map(|id| {
            let b = Count::of_assertion(base, id);
            let v = Count::of_assertion(variant, id);
            let tolerance = if b.passed == b.runs { 0 } else { 1 };
            AssertionCompare {
                id: id.to_string(),
                base: b,
                variant: v,
                regressed: v.passed + tolerance < b.passed,
            }
        })
        .collect()
}

/// How one covering test came out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TestStatus {
    /// Sensitive, and the variant regressed at least one assertion.
    Regressed,
    /// Sensitive, and no assertion regressed.
    NoChange,
    /// The test cannot vouch for the item.
    CannotVouch { reason: String },
}

/// The per-test row of a [`PruneReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestOutcome {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    #[serde(flatten)]
    pub status: TestStatus,
    pub base: Option<Count>,
    pub without: Option<Count>,
    pub variant: Option<Count>,
    pub assertions: Vec<AssertionCompare>,
}

/// Judge one test from its runs. `without` / `variant` are `None` when they were skipped.
pub fn judge(
    test: &TestRef,
    base: &[RunRecord],
    without: Option<&[RunRecord]>,
    variant: Option<&[RunRecord]>,
) -> TestOutcome {
    let mut out = TestOutcome {
        test: test.test_path.clone(),
        name: test.name.clone(),
        status: TestStatus::NoChange,
        base: Some(Count::of(base)),
        without: without.map(Count::of),
        variant: variant.map(Count::of),
        assertions: Vec::new(),
    };
    let cannot = |reason: String| TestStatus::CannotVouch { reason };
    let base_c = Count::of(base);
    let Some(without) = without else {
        out.status = cannot(format!("flaky: passed {base_c} runs as-is"));
        return out;
    };
    match sensitivity(base_c, Count::of(without)) {
        Sensitivity::FlakyBase(c) => out.status = cannot(format!("flaky: passed {c} runs as-is")),
        Sensitivity::Undetected(c) => {
            out.status = cannot(format!("does not detect its steering: passed {c} runs without context"))
        }
        Sensitivity::Sensitive => {
            let Some(variant) = variant else {
                out.status = cannot("variant not run".into());
                return out;
            };
            out.assertions = compare(base, variant);
            if out.assertions.iter().any(|a| a.regressed) {
                out.status = TestStatus::Regressed;
            }
        }
    }
    out
}

/// One regressed assertion of a [`Verdict::Needed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regression {
    pub assertion: String,
    pub base: Count,
    pub variant: Count,
}

/// A sensitive test whose variant did not regress, with its measured pass counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoChange {
    pub test: PathBuf,
    /// Passes as-is.
    pub base: Count,
    /// Passes without the item.
    pub variant: Count,
}

/// The verdict for one item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// A sensitive test regressed without the item.
    Needed { test: PathBuf, regressed: Vec<Regression> },
    /// At least one sensitive test, and none regressed.
    NoChangeDetected { tests: Vec<NoChange>, runs: u32 },
    /// No test could vouch for the item.
    Unverified { reason: String },
}

impl Verdict {
    /// One-line human summary. Never says "not needed".
    pub fn summary(&self) -> String {
        match self {
            Verdict::Needed { test, regressed } => {
                let r: Vec<String> = regressed
                    .iter()
                    .map(|r| format!("\"{}\" ({} -> {})", r.assertion, r.base, r.variant))
                    .collect();
                format!("needed: removing it broke {} in {}", r.join(", "), test.display())
            }
            Verdict::NoChangeDetected { tests, .. } => match tests.as_slice() {
                [t] => format!("no change detected: variant passed {} (as-is {}) across 1 test", t.variant, t.base),
                _ => {
                    let per: Vec<String> = tests
                        .iter()
                        .map(|t| format!("{} variant passed {} (as-is {})", t.test.display(), t.variant, t.base))
                        .collect();
                    format!("no change detected across {} tests: {}", tests.len(), per.join("; "))
                }
            },
            Verdict::Unverified { reason } => format!("unverified: {reason}"),
        }
    }
}

/// Combine per-test outcomes into the item's verdict.
pub fn decide(outcomes: &[TestOutcome], runs: u32) -> Verdict {
    if outcomes.is_empty() {
        return Verdict::Unverified { reason: "no aptitude test covers this item".into() };
    }
    if let Some(o) = outcomes.iter().find(|o| o.status == TestStatus::Regressed) {
        return Verdict::Needed {
            test: o.test.clone(),
            regressed: o
                .assertions
                .iter()
                .filter(|a| a.regressed)
                .map(|a| Regression { assertion: a.id.clone(), base: a.base, variant: a.variant })
                .collect(),
        };
    }
    let sensitive: Vec<NoChange> = outcomes
        .iter()
        .filter(|o| o.status == TestStatus::NoChange)
        .filter_map(|o| Some(NoChange { test: o.test.clone(), base: o.base?, variant: o.variant? }))
        .collect();
    if !sensitive.is_empty() {
        return Verdict::NoChangeDetected { tests: sensitive, runs };
    }
    let reasons: Vec<String> = outcomes
        .iter()
        .map(|o| match &o.status {
            TestStatus::CannotVouch { reason } => format!("{}: {reason}", o.test.display()),
            _ => o.test.display().to_string(),
        })
        .collect();
    Verdict::Unverified { reason: format!("no sensitive test ({})", reasons.join("; ")) }
}

// ---------------------------------------------------------------------------
// Target resolution
// ---------------------------------------------------------------------------

/// Resolve `target` (an item id, or `path:line` with a path absolute or relative to `cwd`).
/// Errors list nearby items.
pub fn resolve_target<'m>(model: &'m SteeringModel, root: &Path, cwd: &Path, target: &str) -> Result<&'m Item> {
    if let Some(item) = model.item(target) {
        return Ok(item);
    }
    let Some((path, line)) = target.rsplit_once(':').and_then(|(p, l)| Some((p, l.parse::<u32>().ok()?))) else {
        // An id: suggest items of the same source.
        let source = target.split('#').next().unwrap_or(target);
        let near: Vec<&Item> = model.items.iter().filter(|i| i.source == Path::new(source)).collect();
        bail!("no steering item with id `{target}`{}", list_items(&near));
    };
    let rel = repo_relative(root, cwd, Path::new(path));
    if let Some(item) = model.item_at(&rel, line) {
        return Ok(item);
    }
    let mut near: Vec<&Item> = model.items.iter().filter(|i| i.source == rel).collect();
    near.sort_by_key(|i| i.lines.0.abs_diff(line).min(i.lines.1.abs_diff(line)));
    near.truncate(5);
    near.sort_by_key(|i| i.lines.0);
    if near.is_empty() && model.source(&rel).is_none() {
        bail!(
            "{} is not a steering source in the model{}",
            rel.display(),
            list_sources(model)
        );
    }
    bail!("no steering item at {}:{line}{}", rel.display(), list_items(&near))
}

/// `p` (absolute, or relative to `cwd`) relative to `root`; `p` itself when outside it.
fn repo_relative(root: &Path, cwd: &Path, p: &Path) -> PathBuf {
    let abs = normalize(&cwd.join(p));
    let canon = abs.canonicalize().unwrap_or_else(|_| abs.clone());
    let root_c = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let cwd_c = cwd.canonicalize().map(|c| normalize(&c.join(p)));
    for cand in [Some(canon), cwd_c.ok(), Some(abs)].into_iter().flatten() {
        if let Ok(rel) = cand.strip_prefix(&root_c).or_else(|_| cand.strip_prefix(root)) {
            return rel.to_path_buf();
        }
    }
    p.to_path_buf()
}

/// Lexically drop `.` and resolve `..` components.
fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn list_items(items: &[&Item]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut s = String::from("; nearby items:");
    for i in items {
        s.push_str(&format!(
            "\n  {}:{}  {}  {}",
            i.source.display(),
            i.lines.0,
            first_line(&i.text),
            i.id
        ));
    }
    s
}

fn list_sources(model: &SteeringModel) -> String {
    if model.sources.is_empty() {
        return " (the model has no sources)".into();
    }
    let names: Vec<String> = model.sources.iter().map(|s| s.path.display().to_string()).collect();
    format!("; sources: {}", names.join(", "))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

// ---------------------------------------------------------------------------
// The experiment
// ---------------------------------------------------------------------------

/// Settings of one prune.
#[derive(Debug, Clone)]
pub struct PruneOptions {
    /// Runs per run kind.
    pub runs: u32,
    /// `--model` override.
    pub model: Option<String>,
    /// Runner config: test discovery and `defaults:`.
    pub config: Config,
    /// Cache file; `None` keeps results in memory only.
    pub cache_path: Option<PathBuf>,
}

/// Unit of the token savings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavingsUnit {
    /// Always loaded: saved every session.
    Session,
    /// A skill body: saved every invocation.
    Invocation,
    /// Loaded on some condition: saved each time it loads.
    Load,
}

/// Tokens saved by removing the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Savings {
    pub tokens: u32,
    pub per: SavingsUnit,
}

/// The item under test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub id: String,
    pub source: PathBuf,
    pub lines: (u32, u32),
    pub text: String,
}

/// Run counts and spend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStats {
    /// Runs executed by this invocation.
    pub new_runs: u32,
    /// Runs reused from the cache.
    pub cached_runs: u32,
    /// Session tokens of the new runs (only those whose log was readable).
    pub tokens_used: u64,
}

/// The result of `aptitude prune` for one item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub target: Target,
    #[serde(flatten)]
    pub verdict: Verdict,
    /// Runs per run kind.
    pub runs: u32,
    pub tests: Vec<TestOutcome>,
    pub savings: Savings,
    pub stats: RunStats,
    /// Tests that could not be loaded during coverage.
    pub warnings: Vec<String>,
}

/// Tokens saved by removing `item`.
pub fn savings(model: &SteeringModel, item: &Item) -> Savings {
    let per = match model.source(&item.source) {
        Some(s) if s.load == Load::Always => SavingsUnit::Session,
        Some(s) if s.kind == SourceKind::Skill || matches!(s.load, Load::OnInvoke { .. }) => SavingsUnit::Invocation,
        _ => SavingsUnit::Load,
    };
    Savings { tokens: item.tokens, per }
}

/// Run the experiment for item `item_id` of `model` (built from the repo at `root`).
/// `progress` receives one line per step.
pub fn prune(
    model: &SteeringModel,
    root: &Path,
    item_id: &str,
    opts: &PruneOptions,
    runner: &dyn Runner,
    progress: &dyn Fn(&str),
) -> Result<PruneReport> {
    if opts.runs == 0 {
        bail!("--runs must be at least 1");
    }
    let root = root.canonicalize().with_context(|| format!("Repo root not found: {}", root.display()))?;
    let item = model.item(item_id).with_context(|| format!("no item with id `{item_id}`"))?;
    let (cov, warnings) = coverage::build(&root, &opts.config, model)?;
    let tests = cov.covers(&item.source).to_vec();

    let mut report = PruneReport {
        target: Target {
            id: item.id.clone(),
            source: item.source.clone(),
            lines: item.lines,
            text: item.text.clone(),
        },
        verdict: Verdict::Unverified { reason: format!("no aptitude test covers {}", item.source.display()) },
        runs: opts.runs,
        tests: Vec::new(),
        savings: savings(model, item),
        stats: RunStats::default(),
        warnings,
    };
    if tests.is_empty() {
        return Ok(report);
    }

    let mut cache = Cache::load(opts.cache_path.as_deref());
    for t in &tests {
        let outcome = run_test(model, &root, item, t, opts, runner, &mut cache, &mut report.stats, progress)?;
        report.tests.push(outcome);
    }
    report.verdict = decide(&report.tests, opts.runs);
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn run_test(
    model: &SteeringModel,
    root: &Path,
    item: &Item,
    t: &TestRef,
    opts: &PruneOptions,
    runner: &dyn Runner,
    cache: &mut Cache,
    stats: &mut RunStats,
    progress: &dyn Fn(&str),
) -> Result<TestOutcome> {
    let test_path = root.join(&t.test_path);
    let cannot = |reason: String| TestOutcome {
        test: t.test_path.clone(),
        name: t.name.clone(),
        status: TestStatus::CannotVouch { reason },
        base: None,
        without: None,
        variant: None,
        assertions: Vec::new(),
    };
    let (test, test_opts) = crate::yaml::load_test_with_options(&test_path)?;
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    if test_opts.fixture.is_none() {
        return Ok(cannot("has no `fixture:`, so it cannot run without its steering".into()));
    }
    if test_opts.context.is_empty() {
        return Ok(cannot("declares no `context:`, so it cannot run without its steering".into()));
    }
    let Some(ws_rel) = edit::workspace_path_for(&test_opts, test_dir, &root.join(&item.source)) else {
        return Ok(cannot(format!("does not copy {} into its workspace", item.source.display())));
    };
    let variant_transforms =
        edit::variant_transforms(model, root, &item.id, &Edit::Remove { item: item.id.clone() }, &ws_rel)?;

    let settings = resolved_settings(&opts.config, &test_opts, opts.model.as_deref());
    let steering = steering_hash(&test_path, &test_opts, &settings);
    let model_name = settings.model.clone().unwrap_or_else(|| "default".into());
    let item_k = item_key(item);

    let mut arm = |kind: RunKind, transforms: &[Transform]| -> Result<Vec<RunRecord>> {
        let key = cache_key(&t.test_path, &model_name, &kind_hash(kind, steering, &item_k));
        let job = RunJob {
            test: &test,
            test_opts: &test_opts,
            test_path: &test_path,
            kind,
            extra_transforms: transforms,
            model: opts.model.as_deref(),
        };
        ensure_runs(cache, &key, &t.test_path, kind, opts.runs, runner, &job, stats, progress)
    };

    let base = arm(RunKind::Base, &[])?;
    if !base_reliable(Count::of(&base)) {
        return Ok(judge(t, &base, None, None));
    }
    let without = arm(RunKind::Without, &[])?;
    if sensitivity(Count::of(&base), Count::of(&without)) != Sensitivity::Sensitive {
        return Ok(judge(t, &base, Some(&without), None));
    }
    let variant = arm(RunKind::Variant, &variant_transforms)?;
    Ok(judge(t, &base, Some(&without), Some(&variant)))
}

/// Make sure the cache holds `n` runs under `key`, running only the missing ones (up to
/// [`PARALLEL_RUNS`] at a time, saving after each batch). Returns the first `n` runs.
#[allow(clippy::too_many_arguments)]
fn ensure_runs(
    cache: &mut Cache,
    key: &str,
    test: &Path,
    kind: RunKind,
    n: u32,
    runner: &dyn Runner,
    job: &RunJob,
    stats: &mut RunStats,
    progress: &dyn Fn(&str),
) -> Result<Vec<RunRecord>> {
    let n = n as usize;
    let have = cache.runs(key).len();
    stats.cached_runs += have.min(n) as u32;
    let kind_name = match kind {
        RunKind::Base => "as-is",
        RunKind::Without => "without context",
        RunKind::Variant => "without the item",
    };
    let mut done = have;
    while done < n {
        let batch = (n - done).min(PARALLEL_RUNS);
        progress(&format!(
            "{}: {kind_name}, runs {}-{} of {n}",
            test.display(),
            done + 1,
            done + batch
        ));
        let results: Vec<Result<TestReport>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..batch).map(|_| s.spawn(|| runner.run(job))).collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("agent run panicked"))))
                .collect()
        });
        let entry = cache.entries.entry(key.to_string()).or_insert_with(|| CacheEntry {
            test: test.to_path_buf(),
            kind: format!("{kind:?}").to_lowercase(),
            runs: Vec::new(),
        });
        let mut first_err = None;
        for r in results {
            match r {
                Ok(report) => {
                    let rec = RunRecord::from_report(&report);
                    stats.new_runs += 1;
                    stats.tokens_used += rec.tokens.unwrap_or(0);
                    entry.runs.push(rec);
                    done += 1;
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        cache.save()?;
        if let Some(e) = first_err {
            return Err(e.context(format!("{}: {kind_name} run failed", test.display())));
        }
    }
    Ok(cache.runs(key)[..n].to_vec())
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn fmt_tokens(n: u64) -> String {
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

/// Text rendering of a report.
pub fn render_text(r: &PruneReport) -> String {
    let mut s = String::new();
    let (a, b) = r.target.lines;
    let loc = if a == b { format!("{}:{a}", r.target.source.display()) } else { format!("{}:{a}-{b}", r.target.source.display()) };
    s.push_str(&format!("{loc}  {}\n", first_line(&r.target.text)));
    s.push_str(&format!("  {}\n", r.verdict.summary()));
    let per = match r.savings.per {
        SavingsUnit::Session => "session",
        SavingsUnit::Invocation => "invocation",
        SavingsUnit::Load => "load",
    };
    let tokens = r.savings.tokens;
    s.push_str(&match r.verdict {
        Verdict::Needed { .. } => format!("  keep (costs {tokens} tokens/{per})\n"),
        _ => format!("  removing it saves {tokens} tokens/{per}\n"),
    });

    if !r.tests.is_empty() {
        s.push_str("\n  test                                      as-is  without  variant  result\n");
        let c = |c: &Option<Count>| c.map(|c| c.to_string()).unwrap_or_else(|| "-".into());
        for t in &r.tests {
            let result = match &t.status {
                TestStatus::Regressed => "regressed".to_string(),
                TestStatus::NoChange => "no change".to_string(),
                TestStatus::CannotVouch { reason } => format!("cannot vouch: {reason}"),
            };
            s.push_str(&format!(
                "  {:<40}  {:>5}  {:>7}  {:>7}  {result}\n",
                t.test.display(),
                c(&t.base),
                c(&t.without),
                c(&t.variant)
            ));
            for a in &t.assertions {
                s.push_str(&format!(
                    "      {:<36}  {:>5}  {:>7}  {:>7}  {}\n",
                    a.id,
                    a.base.to_string(),
                    "",
                    a.variant.to_string(),
                    if a.regressed { "regressed" } else { "" }
                ));
            }
        }
    }
    if let Verdict::Unverified { .. } = r.verdict {
        if r.tests.is_empty() {
            s.push_str(&add_test_hint(&r.target.source));
        }
    }
    for w in &r.warnings {
        s.push_str(&format!("  warning: {w}\n"));
    }
    s.push_str(&format!(
        "\n  runs: {} new, {} cached",
        r.stats.new_runs, r.stats.cached_runs
    ));
    if r.stats.new_runs > 0 {
        s.push_str(&format!("; tokens used: {}", fmt_tokens(r.stats.tokens_used)));
    }
    s.push('\n');
    s
}

/// How to add a test that covers `source`.
pub fn add_test_hint(source: &Path) -> String {
    let src = source.display();
    let ws = source.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| src.to_string());
    format!(
        "\n  To verify it, add a test whose `context:` copies {src} into its workspace, e.g.\n  tests/<name>/test.aptitude.yaml:\n\n    name: \"<behavior the rule asks for>\"\n    prompt: \"<a task where the rule matters>\"\n    fixture: ./fixture\n    context:\n      - {{ path: {ws}, from: <relative path to {src}> }}\n    assertions:\n      - tool: Bash\n        params: {{ command: \"<what the rule requires>\" }}\n\n  The test must pass as-is and fail with `aptitude run --without-context`.\n"
    )
}

// ---------------------------------------------------------------------------
// --apply
// ---------------------------------------------------------------------------

/// What `--apply` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The item was removed from its file.
    Applied,
    /// The user answered no.
    Declined,
    /// The verdict does not allow removal (only `NoChangeDetected` does).
    NotApplicable(String),
    /// Removal is allowed but could not be confirmed (stdin is not a terminal).
    Refused(String),
}

/// A unified diff of `before` -> `after` for one contiguous change, with 3 context lines.
pub fn unified_diff(path: &Path, before: &str, after: &str) -> String {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let max_suffix = a.len().min(b.len()) - prefix;
    let suffix = a.iter().rev().zip(b.iter().rev()).take(max_suffix).take_while(|(x, y)| x == y).count();
    if prefix == a.len() && prefix == b.len() {
        return String::new();
    }
    let ctx = 3;
    let start = prefix.saturating_sub(ctx);
    let a_end = (a.len() - suffix + ctx).min(a.len());
    let b_end = (b.len() - suffix + ctx).min(b.len());
    let mut s = format!("--- a/{0}\n+++ b/{0}\n", path.display());
    s.push_str(&format!("@@ -{},{} +{},{} @@\n", start + 1, a_end - start, start + 1, b_end - start));
    for l in &a[start..prefix] {
        s.push_str(&format!(" {l}\n"));
    }
    for l in &a[prefix..a.len() - suffix] {
        s.push_str(&format!("-{l}\n"));
    }
    for l in &b[prefix..b.len() - suffix] {
        s.push_str(&format!("+{l}\n"));
    }
    for l in &a[a.len() - suffix..a_end] {
        s.push_str(&format!(" {l}\n"));
    }
    s
}

/// `--apply`: for a `NoChangeDetected` verdict, print the diff to `out`, ask for
/// confirmation on `input` (only when `interactive`), and write the file on `y`.
pub fn apply(
    report: &PruneReport,
    model: &SteeringModel,
    root: &Path,
    interactive: bool,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<ApplyOutcome> {
    if !matches!(report.verdict, Verdict::NoChangeDetected { .. }) {
        return Ok(ApplyOutcome::NotApplicable(format!(
            "not applying: only a \"no change detected\" result can be applied ({})",
            report.verdict.summary()
        )));
    }
    let item = model.item(&report.target.id).with_context(|| format!("no item `{}`", report.target.id))?;
    let path = root.join(&item.source);
    let before = std::fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let after = edit::apply(&before, item, &Edit::Remove { item: item.id.clone() })?;
    if !interactive {
        return Ok(ApplyOutcome::Refused(
            "not applying: stdin is not a terminal, so the removal cannot be confirmed".into(),
        ));
    }
    write!(out, "{}", unified_diff(&item.source, &before, &after))?;
    write!(out, "Apply? [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if matches!(answer.trim(), "y" | "Y" | "yes" | "Yes") {
        std::fs::write(&path, after).with_context(|| format!("Failed to write {}", path.display()))?;
        writeln!(out, "Removed {}:{} from {}", item.lines.0, item.lines.1, item.source.display())?;
        Ok(ApplyOutcome::Applied)
    } else {
        Ok(ApplyOutcome::Declined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::AssertionReport;
    use crate::steering::{ItemKind, Source};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    const CLAUDE_MD: &str = "# slugkit\n\n- Use pnpm.\n- Write clean code.\n";

    fn rec(passed: bool, asserts: &[(&str, bool)]) -> RunRecord {
        RunRecord {
            passed,
            assertions: asserts.iter().map(|(id, p)| AssertionResult { id: id.to_string(), passed: *p }).collect(),
            tokens: None,
        }
    }

    fn recs(pass: u32, n: u32) -> Vec<RunRecord> {
        (0..n).map(|i| rec(i < pass, &[("a", i < pass)])).collect()
    }

    fn tref(p: &str) -> TestRef {
        TestRef { test_path: p.into(), name: p.into() }
    }

    fn c(passed: u32, runs: u32) -> Count {
        Count { passed, runs }
    }

    #[test]
    fn sensitivity_thresholds() {
        // Proportional bars for larger n: base >= ceil(0.8 n), without fails >= max(2, ceil(n/2)).
        assert_eq!(sensitivity(c(8, 10), c(5, 10)), Sensitivity::Sensitive);
        assert_eq!(sensitivity(c(7, 10), c(0, 10)), Sensitivity::FlakyBase(c(7, 10)));
        assert_eq!(sensitivity(c(10, 10), c(6, 10)), Sensitivity::Undetected(c(6, 10)));
        assert_eq!(sensitivity(c(5, 6), c(3, 6)), Sensitivity::Sensitive);
        assert_eq!(sensitivity(c(4, 6), c(0, 6)), Sensitivity::FlakyBase(c(4, 6)));
        assert_eq!(sensitivity(c(5, 5), c(3, 5)), Sensitivity::Undetected(c(3, 5)));
        assert_eq!(sensitivity(c(4, 5), c(2, 5)), Sensitivity::Sensitive);
        assert_eq!(sensitivity(c(0, 0), c(0, 0)), Sensitivity::FlakyBase(c(0, 0)));
        // 3 <= n <= 5: base >= n-1, without fails >= 2.
        assert_eq!(sensitivity(c(3, 3), c(0, 3)), Sensitivity::Sensitive);
        assert_eq!(sensitivity(c(2, 3), c(1, 3)), Sensitivity::Sensitive);
        assert_eq!(sensitivity(c(1, 3), c(0, 3)), Sensitivity::FlakyBase(c(1, 3)));
        assert_eq!(sensitivity(c(3, 3), c(2, 3)), Sensitivity::Undetected(c(2, 3)));
        assert_eq!(sensitivity(c(4, 5), c(3, 5)), Sensitivity::Undetected(c(3, 5)));
        // n < 3: all or nothing.
        assert_eq!(sensitivity(c(2, 2), c(0, 2)), Sensitivity::Sensitive);
        assert_eq!(sensitivity(c(1, 2), c(0, 2)), Sensitivity::FlakyBase(c(1, 2)));
        assert_eq!(sensitivity(c(2, 2), c(1, 2)), Sensitivity::Undetected(c(1, 2)));
        assert_eq!(sensitivity(c(1, 1), c(0, 1)), Sensitivity::Sensitive);
    }

    #[test]
    fn compare_tolerance() {
        // Base 3/3: tolerance 0, so 2/3 regresses.
        let cmp = compare(&recs(3, 3), &recs(2, 3));
        assert!(cmp[0].regressed);
        // Base 2/3: tolerance 1, so 1/3 does not regress, 0/3 does.
        assert!(!compare(&recs(2, 3), &recs(1, 3))[0].regressed);
        assert!(compare(&recs(2, 3), &recs(0, 3))[0].regressed);
        // A variant run missing an assertion counts as a failure of it.
        let v = vec![rec(true, &[]), rec(true, &[("a", true)])];
        assert!(compare(&recs(2, 2), &v)[0].regressed);
    }

    #[test]
    fn verdicts() {
        let t = tref("tests/a.yaml");
        // Needed.
        let o = judge(&t, &recs(3, 3), Some(&recs(0, 3)), Some(&recs(0, 3)));
        assert_eq!(o.status, TestStatus::Regressed);
        match decide(&[o], 3) {
            Verdict::Needed { test, regressed } => {
                assert_eq!(test, PathBuf::from("tests/a.yaml"));
                assert_eq!(regressed, vec![Regression { assertion: "a".into(), base: c(3, 3), variant: c(0, 3) }]);
            }
            v => panic!("{v:?}"),
        }
        // No change, worded correctly.
        let o = judge(&t, &recs(3, 3), Some(&recs(0, 3)), Some(&recs(3, 3)));
        let v = decide(std::slice::from_ref(&o), 3);
        let nc = |t: &str, b, v| NoChange { test: t.into(), base: b, variant: v };
        assert_eq!(v, Verdict::NoChangeDetected { tests: vec![nc("tests/a.yaml", c(3, 3), c(3, 3))], runs: 3 });
        assert_eq!(v.summary(), "no change detected: variant passed 3/3 (as-is 3/3) across 1 test");
        assert!(!v.summary().contains("not needed"));
        // The summary reports the measured variant passes, never more.
        let o2 = judge(&tref("tests/c.yaml"), &recs(2, 3), Some(&recs(0, 3)), Some(&recs(1, 3)));
        assert_eq!(o2.status, TestStatus::NoChange);
        let v = decide(&[o.clone(), o2], 3);
        assert_eq!(
            v.summary(),
            "no change detected across 2 tests: tests/a.yaml variant passed 3/3 (as-is 3/3); \
             tests/c.yaml variant passed 1/3 (as-is 2/3)"
        );
        // A regressing test wins over a no-change one.
        let r = judge(&tref("tests/b.yaml"), &recs(3, 3), Some(&recs(0, 3)), Some(&recs(1, 3)));
        assert!(matches!(decide(&[o, r], 3), Verdict::Needed { .. }));
    }

    #[test]
    fn unverified_reasons() {
        let t = tref("tests/a.yaml");
        // Flaky base.
        let flaky = judge(&t, &recs(1, 3), None, None);
        let Verdict::Unverified { reason } = decide(&[flaky], 3) else { panic!() };
        assert!(reason.contains("flaky: passed 1/3"), "{reason}");
        // Does not detect its steering.
        let blind = judge(&t, &recs(3, 3), Some(&recs(3, 3)), None);
        let Verdict::Unverified { reason } = decide(&[blind], 3) else { panic!() };
        assert!(reason.contains("does not detect its steering: passed 3/3"), "{reason}");
        // No covering test.
        assert!(matches!(decide(&[], 3), Verdict::Unverified { .. }));
    }

    // -- end to end with a stub runner -------------------------------------------------

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn item(id: &str, line: u32, text: &str) -> Item {
        Item {
            id: id.into(),
            source: "CLAUDE.md".into(),
            lines: (line, line),
            kind: ItemKind::Bullet,
            section: vec!["slugkit".into()],
            text: text.into(),
            tokens: 5,
            refs: vec![],
        }
    }

    fn model(root: &Path) -> SteeringModel {
        SteeringModel {
            version: 1,
            root: root.into(),
            sources: vec![Source {
                path: "CLAUDE.md".into(),
                kind: SourceKind::ClaudeMd,
                load: Load::Always,
                tokens: 20,
                frontmatter: None,
                skill: None,
            }],
            items: vec![
                item("CLAUDE.md#slugkit/heading", 1, "# slugkit"),
                item("CLAUDE.md#slugkit/pnpm", 3, "- Use pnpm."),
                item("CLAUDE.md#slugkit/filler", 4, "- Write clean code."),
            ],
        }
    }

    /// A tiny repo: CLAUDE.md, one test copying it in, optionally a second test that does not.
    fn repo(extra_test: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(&r.join("CLAUDE.md"), CLAUDE_MD);
        write(&r.join("tests/a/fixture/package.json"), "{}");
        write(
            &r.join("tests/a/t.aptitude.yaml"),
            "name: A\nprompt: p\nfixture: fixture\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nassertions: []\n",
        );
        if let Some(y) = extra_test {
            write(&r.join("tests/b/fixture/x"), "x");
            write(&r.join("tests/b/t.aptitude.yaml"), y);
        }
        dir
    }

    /// Stub runner: the workspace "uses pnpm" unless the pnpm rule is absent.
    struct Stub {
        calls: AtomicUsize,
        kinds: Mutex<Vec<RunKind>>,
        /// Base / without results.
        base_pass: bool,
        without_pass: bool,
    }

    impl Stub {
        fn new(base_pass: bool, without_pass: bool) -> Self {
            Stub { calls: AtomicUsize::new(0), kinds: Mutex::new(vec![]), base_pass, without_pass }
        }
    }

    impl Runner for Stub {
        fn run(&self, job: &RunJob) -> Result<TestReport> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.kinds.lock().unwrap().push(job.kind);
            let passed = match job.kind {
                RunKind::Base => self.base_pass,
                RunKind::Without => self.without_pass,
                RunKind::Variant => match &job.extra_transforms[0] {
                    Transform::Replace(_, text) => text.contains("pnpm"),
                    t => panic!("{t:?}"),
                },
            };
            Ok(TestReport {
                name: "A".into(),
                assertions: vec![AssertionReport {
                    id: "uses-pnpm".into(),
                    description: "d".into(),
                    passed,
                    message: None,
                }],
                ..Default::default()
            })
        }
    }

    fn opts(runs: u32, cache: Option<PathBuf>) -> PruneOptions {
        PruneOptions { runs, model: Some("haiku".into()), config: Config::default(), cache_path: cache }
    }

    #[test]
    fn prune_needed_and_no_change() {
        let dir = repo(None);
        let m = model(dir.path());
        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &opts(3, None), &stub, &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::Needed { .. }), "{r:?}");
        assert_eq!(stub.calls.load(Ordering::SeqCst), 9);
        assert_eq!(r.savings, Savings { tokens: 5, per: SavingsUnit::Session });

        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(3, None), &stub, &|_| {}).unwrap();
        let want = NoChange { test: "tests/a/t.aptitude.yaml".into(), base: c(3, 3), variant: c(3, 3) };
        assert_eq!(r.verdict, Verdict::NoChangeDetected { tests: vec![want], runs: 3 });
        let text = render_text(&r);
        assert!(text.contains("no change detected: variant passed 3/3 (as-is 3/3) across 1 test"), "{text}");
        assert!(text.contains("CLAUDE.md:4  - Write clean code."), "{text}");
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["verdict"], "no_change_detected");
        assert_eq!(json["tests"][0]["status"], "no_change");
    }

    #[test]
    fn prune_skips_runs_for_insensitive_tests() {
        let dir = repo(None);
        let m = model(dir.path());
        // Flaky base: only the base arm runs.
        let stub = Stub::new(false, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2, None), &stub, &|_| {}).unwrap();
        assert!(matches!(&r.verdict, Verdict::Unverified { reason } if reason.contains("flaky")), "{r:?}");
        assert_eq!(*stub.kinds.lock().unwrap(), vec![RunKind::Base; 2]);
        // Steering not detected: base and without run, variant does not.
        let stub = Stub::new(true, true);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2, None), &stub, &|_| {}).unwrap();
        assert!(matches!(&r.verdict, Verdict::Unverified { reason } if reason.contains("does not detect")), "{r:?}");
        assert_eq!(stub.calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn prune_unverified_without_coverage_or_workspace_copy() {
        // No test covers the source.
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("CLAUDE.md"), CLAUDE_MD);
        let m = model(dir.path());
        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &opts(2, None), &stub, &|_| {}).unwrap();
        assert_eq!(r.verdict, Verdict::Unverified { reason: "no aptitude test covers CLAUDE.md".into() });
        assert!(render_text(&r).contains("from: <relative path to CLAUDE.md>"));
        assert_eq!(stub.calls.load(Ordering::SeqCst), 0);

        // Covered, but the test has no fixture, so it cannot run without its steering.
        let dir = tempfile::tempdir().unwrap();
        let r0 = dir.path();
        write(&r0.join("CLAUDE.md"), CLAUDE_MD);
        write(
            &r0.join("tests/a/t.aptitude.yaml"),
            "name: A\nprompt: p\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nassertions: []\n",
        );
        let m = model(r0);
        let r = prune(&m, r0, "CLAUDE.md#slugkit/pnpm", &opts(2, None), &stub, &|_| {}).unwrap();
        let Verdict::Unverified { reason } = &r.verdict else { panic!("{r:?}") };
        assert!(reason.contains("has no `fixture:`"), "{reason}");
        assert_eq!(stub.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cache_hit_and_extend() {
        let dir = repo(None);
        let m = model(dir.path());
        let cache = dir.path().join(CACHE_PATH);
        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2, Some(cache.clone())), &stub, &|_| {})
            .unwrap();
        assert_eq!(stub.calls.load(Ordering::SeqCst), 6);
        assert_eq!(r.stats, RunStats { new_runs: 6, cached_runs: 0, tokens_used: 0 });
        assert!(cache.exists());

        // Rerun: everything cached.
        let stub = Stub::new(true, false);
        let r2 = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2, Some(cache.clone())), &stub, &|_| {})
            .unwrap();
        assert_eq!(stub.calls.load(Ordering::SeqCst), 0);
        assert_eq!(r2.verdict, r.verdict);
        assert_eq!(r2.stats.cached_runs, 6);

        // --runs 3: one extra run per arm.
        let stub = Stub::new(true, false);
        let r3 = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(3, Some(cache.clone())), &stub, &|_| {})
            .unwrap();
        assert_eq!(stub.calls.load(Ordering::SeqCst), 3);
        assert_eq!(r3.stats, RunStats { new_runs: 3, cached_runs: 6, tokens_used: 0 });

        // A different item reuses base/without, runs only its variant.
        let stub = Stub::new(true, false);
        prune(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &opts(3, Some(cache.clone())), &stub, &|_| {}).unwrap();
        assert_eq!(*stub.kinds.lock().unwrap(), vec![RunKind::Variant; 3]);

        // Editing the steering invalidates every arm.
        write(&dir.path().join("CLAUDE.md"), &format!("{CLAUDE_MD}- More.\n"));
        let stub = Stub::new(true, false);
        prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(1, Some(cache)), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn cache_keys_differ_by_kind_model_and_item() {
        let p = Path::new("tests/a.yaml");
        let k = |kind, model, text| cache_key(p, model, &kind_hash(kind, 1, text));
        assert_ne!(k(RunKind::Base, "haiku", ""), k(RunKind::Without, "haiku", ""));
        assert_ne!(k(RunKind::Base, "haiku", ""), k(RunKind::Base, "sonnet", ""));
        assert_ne!(k(RunKind::Variant, "haiku", "a"), k(RunKind::Variant, "haiku", "b"));
        assert_eq!(k(RunKind::Base, "haiku", "a"), k(RunKind::Base, "haiku", "b"));
        assert_eq!(k(RunKind::Base, "haiku", "").len(), 8);

        // Identical bullets in different files (or lines) are different variants.
        let mut a = item("CLAUDE.md#x/a", 3, "- Use pnpm.");
        let mut b = a.clone();
        b.source = "db/CLAUDE.md".into();
        assert_ne!(k(RunKind::Variant, "haiku", &item_key(&a)), k(RunKind::Variant, "haiku", &item_key(&b)));
        let before = item_key(&a);
        a.lines = (4, 4);
        assert_ne!(before, item_key(&a));
    }

    #[test]
    fn steering_hash_covers_fixture_settings_and_symlinks() {
        let dir = repo(None);
        let r = dir.path();
        let test_path = r.join("tests/a/t.aptitude.yaml");
        let (_, topts) = crate::yaml::load_test_with_options(&test_path).unwrap();
        let cfg = Config::default();
        let h = |cfg: &Config| steering_hash(&test_path, &topts, &resolved_settings(cfg, &topts, None));
        let h0 = h(&cfg);
        assert_eq!(h0, h(&cfg));

        // A fixture file that is not part of `context:`.
        write(&r.join("tests/a/fixture/package.json"), "{\"name\": \"x\"}");
        let h1 = h(&cfg);
        assert_ne!(h0, h1);

        // A config default (resolved through the same precedence as execute).
        let mut cfg2 = Config::default();
        cfg2.defaults.permission_mode = Some("acceptEdits".into());
        assert_ne!(h1, h(&cfg2));
        cfg2.defaults = Default::default();
        cfg2.defaults.agent_args = vec!["--x".into()];
        assert_ne!(h1, h(&cfg2));
        // --model resolves into the settings too.
        assert_ne!(
            steering_hash(&test_path, &topts, &resolved_settings(&cfg, &topts, Some("haiku"))),
            h1
        );

        // Files reached through a symlinked fixture directory are hashed.
        #[cfg(unix)]
        {
            write(&r.join("shared/data.txt"), "one");
            std::os::unix::fs::symlink(r.join("shared"), r.join("tests/a/fixture/shared")).unwrap();
            let h2 = h(&cfg);
            write(&r.join("shared/data.txt"), "two");
            assert_ne!(h2, h(&cfg));
        }
    }

    #[test]
    fn resolve_targets() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        assert_eq!(resolve_target(&m, &root, &root, "CLAUDE.md:3").unwrap().id, "CLAUDE.md#slugkit/pnpm");
        assert_eq!(resolve_target(&m, &root, &root, "./CLAUDE.md:4").unwrap().id, "CLAUDE.md#slugkit/filler");
        let abs = format!("{}:4", root.join("CLAUDE.md").display());
        assert_eq!(resolve_target(&m, &root, &root, &abs).unwrap().id, "CLAUDE.md#slugkit/filler");
        assert_eq!(resolve_target(&m, &root, &root, "CLAUDE.md#slugkit/pnpm").unwrap().lines, (3, 3));

        let e = resolve_target(&m, &root, &root, "CLAUDE.md:2").unwrap_err().to_string();
        assert!(e.contains("no steering item at CLAUDE.md:2") && e.contains("CLAUDE.md:3  - Use pnpm."), "{e}");
        let e = resolve_target(&m, &root, &root, "CLAUDE.md#nope").unwrap_err().to_string();
        assert!(e.contains("no steering item with id") && e.contains("CLAUDE.md#slugkit/filler"), "{e}");
        let e = resolve_target(&m, &root, &root, "other.md:1").unwrap_err().to_string();
        assert!(e.contains("not a steering source") && e.contains("sources: CLAUDE.md"), "{e}");
    }

    #[test]
    fn resolve_target_is_relative_to_cwd() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        write(&root.join("db/CLAUDE.md"), "# db\n\n- Use migrations.\n");
        let mut m = model(&root);
        let mut db = item("db/CLAUDE.md#db/migrations", 3, "- Use migrations.");
        db.source = "db/CLAUDE.md".into();
        m.items.push(db);
        let mut src = m.sources[0].clone();
        src.path = "db/CLAUDE.md".into();
        m.sources.push(src);

        let cwd = root.join("db");
        assert_eq!(resolve_target(&m, &root, &cwd, "CLAUDE.md:3").unwrap().id, "db/CLAUDE.md#db/migrations");
        assert_eq!(resolve_target(&m, &root, &cwd, "../CLAUDE.md:3").unwrap().id, "CLAUDE.md#slugkit/pnpm");
        // A non-canonical cwd spelling still resolves.
        let odd = root.join("db/../db");
        assert_eq!(resolve_target(&m, &root, &odd, "./CLAUDE.md:3").unwrap().id, "db/CLAUDE.md#db/migrations");
    }

    fn report_with(verdict: Verdict) -> PruneReport {
        PruneReport {
            target: Target {
                id: "CLAUDE.md#slugkit/filler".into(),
                source: "CLAUDE.md".into(),
                lines: (4, 4),
                text: "- Write clean code.".into(),
            },
            verdict,
            runs: 2,
            tests: vec![],
            savings: Savings { tokens: 5, per: SavingsUnit::Session },
            stats: RunStats::default(),
            warnings: vec![],
        }
    }

    #[test]
    fn apply_refusals_and_confirm() {
        let dir = repo(None);
        let root = dir.path();
        let m = model(root);
        let mut out = Vec::new();

        for v in [
            Verdict::Needed { test: "t".into(), regressed: vec![] },
            Verdict::Unverified { reason: "r".into() },
        ] {
            let o = apply(&report_with(v), &m, root, true, &mut &b"y\n"[..], &mut out).unwrap();
            assert!(matches!(o, ApplyOutcome::NotApplicable(_)), "{o:?}");
        }
        let nc = report_with(Verdict::NoChangeDetected {
            tests: vec![NoChange { test: "t".into(), base: c(2, 2), variant: c(2, 2) }],
            runs: 2,
        });
        let o = apply(&nc, &m, root, false, &mut &b"y\n"[..], &mut out).unwrap();
        assert!(matches!(o, ApplyOutcome::Refused(ref m) if m.contains("not a terminal")), "{o:?}");
        assert_eq!(std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(), CLAUDE_MD);

        let o = apply(&nc, &m, root, true, &mut &b"n\n"[..], &mut out).unwrap();
        assert_eq!(o, ApplyOutcome::Declined);
        assert_eq!(std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(), CLAUDE_MD);

        let mut out = Vec::new();
        let o = apply(&nc, &m, root, true, &mut &b"y\n"[..], &mut out).unwrap();
        assert_eq!(o, ApplyOutcome::Applied);
        assert_eq!(std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(), "# slugkit\n\n- Use pnpm.\n");
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("@@ -1,4 +1,3 @@\n # slugkit\n \n - Use pnpm.\n-- Write clean code.\n"), "{out}");
        assert!(out.contains("Apply? [y/N]"));
    }

    #[test]
    fn diff_middle_line() {
        let d = unified_diff(Path::new("f"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n", "1\n2\n3\n4\n6\n7\n8\n9\n");
        assert_eq!(d, "--- a/f\n+++ b/f\n@@ -2,7 +2,6 @@\n 2\n 3\n 4\n-5\n 6\n 7\n 8\n");
        assert_eq!(unified_diff(Path::new("f"), "a\n", "a\n"), "");
    }

    /// Live: prune the filler line and the pnpm line of `tests/fixtures/prune` with haiku,
    /// 2 runs per arm. Needs `claude` installed and logged in.
    #[test]
    #[ignore]
    fn live_prune_fixture() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prune");
        // Work on a copy so the cache and any edits stay out of the repo.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        copy_dir(&src, &root);
        let root = root.canonicalize().unwrap();

        let cfg = crate::lint::LintConfig::load(&root.join(".aptitude.yaml")).unwrap();
        let mut m = crate::steering::build(&root, &cfg.steering).unwrap();
        if m.items.is_empty() {
            eprintln!("NOTE: steering::build returned no items (stub); using a hand-built model");
            let text = std::fs::read_to_string(root.join("CLAUDE.md")).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            m = model(&root);
            m.items[0].text = lines[0].into();
            m.items[1].text = lines[2].into();
            m.items[2].text = lines[3].into();
        }
        let filler = resolve_target(&m, &root, &root, "CLAUDE.md:4").unwrap().id.clone();
        let pnpm = resolve_target(&m, &root, &root, "CLAUDE.md:3").unwrap().id.clone();
        let o = PruneOptions {
            runs: cfg.prune.runs,
            model: Some("haiku".into()),
            config: Config::default(),
            cache_path: Some(root.join(CACHE_PATH)),
        };
        let runner = LiveRunner { config: Config::default() };
        for id in [filler, pnpm] {
            let r = prune(&m, &root, &id, &o, &runner, &|l| eprintln!("  {l}")).unwrap();
            eprintln!("{}", render_text(&r));
        }
    }

    fn copy_dir(from: &Path, to: &Path) {
        for e in walkdir::WalkDir::new(from) {
            let e = e.unwrap();
            let dest = to.join(e.path().strip_prefix(from).unwrap());
            if e.file_type().is_dir() {
                std::fs::create_dir_all(&dest).unwrap();
            } else {
                std::fs::copy(e.path(), &dest).unwrap();
            }
        }
    }
}
