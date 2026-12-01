//! `aptitude prune` for a single steering item: mutation testing for steering.
//!
//! For every selected test covering the item's source file, three arms are compared:
//!
//! - **as-is**: the test as written;
//! - **without**: the test with its `context:` stripped (`--without-context`);
//! - **variant**: the test with only the item removed.
//!
//! Sensitivity is judged **per assertion**. An assertion can vouch for steering only if it
//! is *sensitive*: it passes as-is at least [`base_reliable`]'s bar and fails without context
//! at least [`without_detects`]'s bar. An assertion that never passes as-is is *failing
//! as-is* (a broken test, reported, not flaky); one that passes sometimes but under the bar is
//! *flaky*; one that still passes without context is *undetected*. A test vouches through its
//! sensitive assertions only: the item is [`Verdict::Needed`] when a sensitive assertion
//! regresses in the variant, and [`Verdict::NoChangeDetected`] (never "not needed") when
//! none does. See `docs/design/steering-lint.md` section 7.
//!
//! **Selection.** By default only covering tests with at least one assertion that is
//! sensitive or not yet measured *and* whose terms overlap the item's ([`overlap`]) run; when
//! none does, prune says so and runs nothing. [`Selection::All`] (`--all-tests`) runs every
//! covering test, [`Selection::Tests`] (`--test`) the named ones.
//!
//! **Reuse.** Every run is appended to the run ledger (`.aptitude/runs.jsonl`, source
//! `prune`; see [`crate::ledger`]), and earlier ledger records with the same test path, arm,
//! steering hash ([`steering_hash`]) and model count toward the runs needed, whichever
//! command made them (`run`, `check`, `prune`). The most recent `runs` records of an arm are
//! used. The old `.aptitude/cache/prune.json` is migrated: when a prune needs an arm that
//! the old cache holds for the current steering, those runs are moved into the ledger and
//! the entry is dropped from the old file (deleted once empty). `--dry-run` reads both and
//! writes neither.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::agents::AgentOptions;
use crate::config::{Config, RunSettings};
use crate::execute::{execute_test_with_options, RunOptions};
use crate::ledger::{self, Arm};
use crate::lint::diagnostic::Edit;
use crate::report::TestReport;
use crate::steering::{fnv1a32, Item, Load, SourceKind, SteeringModel, TestRef};
use crate::workspace::Transform;
use crate::yaml::{Assertion, ContextEntry, Test, TestOptions};

pub use crate::ledger::AssertionResult;

use super::{coverage, edit};

/// Repo-relative path of the old prune cache (migrated into the ledger on use).
pub const CACHE_PATH: &str = ".aptitude/cache/prune.json";

/// `source` of the ledger records prune writes.
pub const SOURCE: &str = "prune";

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

impl RunKind {
    /// The ledger arm of this kind for item `item_id`.
    pub fn arm(self, item_id: &str) -> Arm {
        match self {
            RunKind::Base => Arm::AsIs,
            RunKind::Without => Arm::WithoutContext,
            RunKind::Variant => Arm::Variant { item_id: item_id.to_string() },
        }
    }

    fn describe(self) -> &'static str {
        match self {
            RunKind::Base => "as-is",
            RunKind::Without => "without context",
            RunKind::Variant => "without the item",
        }
    }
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
// Run records, the ledger and the old cache
// ---------------------------------------------------------------------------

/// The part of one run the verdict needs.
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
        let tokens = read_log(report).map(|log| crate::trigger::session_tokens(&log));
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

    fn from_ledger(r: &ledger::RunRecord) -> Self {
        RunRecord { passed: r.passed, assertions: r.assertions.clone(), tokens: r.tokens }
    }

    fn assertion_passed(&self, id: &str) -> bool {
        self.assertions.iter().any(|a| a.id == id && a.passed)
    }
}

fn read_log(report: &TestReport) -> Option<String> {
    report.session_log_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok())
}

/// `skill` params of `Skill` tool calls in a session log, in order.
pub fn skills_in_log(log: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in log.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            continue;
        }
        for c in v["message"]["content"].as_array().into_iter().flatten() {
            if c["type"] == "tool_use" && c["name"] == "Skill" {
                if let Some(s) = c["input"]["skill"].as_str() {
                    out.push(s.to_string());
                }
            }
        }
    }
    out
}

/// Names of the skills a test's `context:` installs (`.claude/skills/<name>`).
fn context_skills(opts: &TestOptions) -> Vec<String> {
    let mut out = Vec::new();
    for e in &opts.context {
        let p = match e {
            ContextEntry::From { path, .. } | ContextEntry::Replace { path, .. } | ContextEntry::Path(path) => path,
        };
        let parts: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        if let Some(i) = parts.windows(2).position(|w| w[0] == ".claude" && w[1] == "skills") {
            if let Some(name) = parts.get(i + 2) {
                if !out.contains(name) {
                    out.push(name.clone());
                }
            }
        }
    }
    out
}

/// What identifies an arm's runs: the ledger tuple, plus the old cache's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmKey {
    /// Repo-relative test path.
    pub test_path: PathBuf,
    pub arm: Arm,
    /// 8 hex chars of [`steering_hash`].
    pub steering_hash: String,
    /// Resolved model (`None` = the agent's default).
    pub model: Option<String>,
    /// Key of the same arm in the old prune cache.
    pub legacy_key: String,
}

/// One entry of the old prune cache.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub test: PathBuf,
    pub kind: String,
    pub runs: Vec<RunRecord>,
}

/// The old prune cache (`.aptitude/cache/prune.json`), read for migration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    pub version: u32,
    pub entries: BTreeMap<String, CacheEntry>,
}

/// Runs available for reuse: ledger records, plus not-yet-migrated old cache entries.
/// `persist: false` keeps everything in memory (nothing is read or written).
pub struct Store {
    root: PathBuf,
    persist: bool,
    records: Vec<ledger::RunRecord>,
    legacy: Cache,
    /// Unix seconds of the old cache file (the `ts` migrated records get).
    legacy_ts: i64,
}

impl Store {
    /// Open the ledger and old cache under `root`.
    pub fn open(root: &Path, persist: bool) -> Self {
        let mut s = Store { root: root.to_path_buf(), persist, records: Vec::new(), legacy: Cache::default(), legacy_ts: 0 };
        if !persist {
            return s;
        }
        s.records = ledger::read(root);
        let p = root.join(CACHE_PATH);
        if let Some(c) = std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| serde_json::from_str::<Cache>(&t).ok())
            .filter(|c| c.version == 1)
        {
            s.legacy = c;
            s.legacy_ts = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
        }
        s
    }

    /// The most recent `n` runs of `key` (old cache runs count as older than ledger
    /// records), each with the source that made it.
    pub fn runs(&self, key: &ArmKey, n: usize) -> Vec<(RunRecord, String)> {
        let mut all: Vec<(RunRecord, String)> = self
            .legacy
            .entries
            .get(&key.legacy_key)
            .map(|e| e.runs.iter().map(|r| (r.clone(), SOURCE.to_string())).collect())
            .unwrap_or_default();
        all.extend(
            self.records
                .iter()
                .filter(|r| {
                    r.test_path == key.test_path
                        && r.arm == key.arm
                        && r.steering_hash == key.steering_hash
                        && r.model == key.model
                })
                .map(|r| (RunRecord::from_ledger(r), r.source.clone())),
        );
        let skip = all.len().saturating_sub(n);
        all.split_off(skip)
    }

    /// Move the old cache's runs of `key` into the ledger.
    fn migrate(&mut self, key: &ArmKey, test_name: &str) -> Result<()> {
        let Some(entry) = self.legacy.entries.remove(&key.legacy_key) else { return Ok(()) };
        for r in &entry.runs {
            self.add(ledger::RunRecord {
                v: ledger::VERSION,
                ts: self.legacy_ts,
                source: SOURCE.into(),
                test_path: key.test_path.clone(),
                test_name: test_name.to_string(),
                arm: key.arm.clone(),
                steering_hash: key.steering_hash.clone(),
                model: key.model.clone(),
                session_log: None,
                passed: r.passed,
                assertions: r.assertions.clone(),
                skill_invoked: None,
                skills_invoked: Vec::new(),
                tokens: r.tokens,
            })?;
        }
        if !self.persist {
            return Ok(());
        }
        let p = self.root.join(CACHE_PATH);
        if self.legacy.entries.is_empty() {
            let _ = std::fs::remove_file(&p);
        } else {
            std::fs::write(&p, serde_json::to_string_pretty(&self.legacy)? + "\n")
                .with_context(|| format!("Failed to write {}", p.display()))?;
        }
        Ok(())
    }

    /// Record one run (appended to the ledger when persistent).
    fn add(&mut self, rec: ledger::RunRecord) -> Result<()> {
        if self.persist {
            ledger::append(&self.root, &rec)?;
        }
        self.records.push(rec);
        Ok(())
    }
}

/// Old cache key: fnv1a32 (8 hex chars) of the test path, the model and the steering hash
/// of the run kind (`base:<h>`, `without:<h>`, `variant:<h>:<item text hash>`).
pub fn cache_key(test_path: &Path, model: &str, kind_hash: &str) -> String {
    let s = format!("{}\0{}\0{}", test_path.display(), model, kind_hash);
    format!("{:08x}", fnv1a32(s.as_bytes()))
}

/// The steering-content part of an old cache key for `kind`. `steering` is
/// [`steering_hash`] of the test; `item` is [`item_key`] of the removed item (variant only).
pub fn kind_hash(kind: RunKind, steering: u32, item: &str) -> String {
    match kind {
        RunKind::Base => format!("base:{steering:08x}"),
        RunKind::Without => format!("without:{steering:08x}"),
        RunKind::Variant => format!("variant:{steering:08x}:{:08x}", fnv1a32(item.as_bytes())),
    }
}

/// What identified a removed item in an old cache variant key: its source path, line range
/// and text.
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

/// As-is must pass at least `ceil(0.8 n)` of `n` runs (`n - 1` for `3 <= n <= 5`, all of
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

/// What one assertion can say about the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Label {
    /// Not measured yet (or not all of its runs are in).
    Unknown,
    /// Never passes as-is: the test is broken, not flaky. Excluded.
    FailingAsIs,
    /// Passes as-is sometimes, under the bar. Excluded.
    Flaky,
    /// Still passes without context: it does not detect its steering. Excluded.
    Undetected,
    /// Passes as-is and fails without context: it can vouch (variant not run yet).
    Sensitive,
    /// Sensitive, and the variant did not regress it.
    NoChange,
    /// Sensitive, and the variant regressed it.
    Regressed,
}

impl Label {
    fn text(self) -> &'static str {
        match self {
            Label::Unknown => "not measured",
            Label::FailingAsIs => "failing as-is",
            Label::Flaky => "flaky",
            Label::Undetected => "undetected",
            Label::Sensitive => "sensitive",
            Label::NoChange => "no change",
            Label::Regressed => "regressed",
        }
    }

    /// Sensitive (any stage of it) or not yet measured: worth running for.
    pub fn selectable(self) -> bool {
        !matches!(self, Label::FailingAsIs | Label::Flaky | Label::Undetected)
    }

    fn sensitive(self) -> bool {
        matches!(self, Label::Sensitive | Label::NoChange | Label::Regressed)
    }
}

/// An assertion's sensitivity from its as-is and without-context counts (`None` while the
/// arm's runs are not all in): [`Label::Unknown`], [`Label::FailingAsIs`] (0 passes as-is),
/// [`Label::Flaky`] (below [`base_reliable`]), [`Label::Undetected`] (below
/// [`without_detects`]) or [`Label::Sensitive`].
pub fn assertion_label(base: Option<Count>, without: Option<Count>) -> Label {
    let Some(b) = base.filter(|b| b.runs > 0) else { return Label::Unknown };
    if b.passed == 0 {
        return Label::FailingAsIs;
    }
    if !base_reliable(b) {
        return Label::Flaky;
    }
    match without.filter(|w| w.runs > 0) {
        None => Label::Unknown,
        Some(w) if without_detects(w) => Label::Sensitive,
        Some(_) => Label::Undetected,
    }
}

/// Whether `variant` regressed against `base`: variant passes below base passes minus a
/// tolerance (0 when base passed every run, else 1).
pub fn regressed(base: Count, variant: Count) -> bool {
    let tolerance = if base.passed == base.runs { 0 } else { 1 };
    variant.passed + tolerance < base.passed
}

/// Base vs. variant pass counts of one assertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionCompare {
    pub id: String,
    pub base: Count,
    pub variant: Count,
    pub regressed: bool,
}

/// Compare per-assertion pass counts ([`regressed`]); ids in first-seen order. A run
/// missing an assertion counts as a failure of it.
pub fn compare(base: &[RunRecord], variant: &[RunRecord]) -> Vec<AssertionCompare> {
    ids_of(&[base, variant])
        .into_iter()
        .map(|id| {
            let b = Count::of_assertion(base, &id);
            let v = Count::of_assertion(variant, &id);
            AssertionCompare { regressed: regressed(b, v), id, base: b, variant: v }
        })
        .collect()
}

/// Assertion ids of `arms`' runs in first-seen order.
fn ids_of(arms: &[&[RunRecord]]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for r in arms.iter().flat_map(|a| a.iter()) {
        for a in &r.assertions {
            if !ids.contains(&a.id) {
                ids.push(a.id.clone());
            }
        }
    }
    ids
}

/// One assertion of one test: its counts per arm and what it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionRow {
    pub id: String,
    pub as_is: Option<Count>,
    pub without: Option<Count>,
    pub variant: Option<Count>,
    pub label: Label,
    /// The item's terms this assertion checks (see [`overlap`]).
    pub overlap: Vec<String>,
}

impl AssertionRow {
    /// Why this assertion is excluded, if it is.
    pub fn exclusion(&self) -> Option<String> {
        let c = |c: Option<Count>| c.map(|c| c.to_string()).unwrap_or_else(|| "-".into());
        match self.label {
            Label::FailingAsIs => Some(format!("assertion {} fails as-is {} (fix the test)", self.id, c(self.as_is))),
            Label::Flaky => Some(format!("assertion {} is flaky: passes {} as-is", self.id, c(self.as_is))),
            Label::Undetected => Some(format!(
                "assertion {} passes {} without context (does not detect its steering)",
                self.id,
                c(self.without)
            )),
            _ => None,
        }
    }
}

/// Per-assertion rows from the runs of each arm (`None` = arm not run or incomplete).
/// `overlap_of` gives an assertion id's overlapping item terms.
pub fn rows(
    base: &[RunRecord],
    without: Option<&[RunRecord]>,
    variant: Option<&[RunRecord]>,
    overlap_of: &dyn Fn(&str) -> Vec<String>,
) -> Vec<AssertionRow> {
    let mut arms: Vec<&[RunRecord]> = vec![base];
    arms.extend(without);
    arms.extend(variant);
    let some = |r: &[RunRecord], id: &str| (!r.is_empty()).then(|| Count::of_assertion(r, id));
    ids_of(&arms)
        .into_iter()
        .map(|id| {
            let as_is = some(base, &id);
            let w = without.and_then(|w| some(w, &id));
            let v = variant.and_then(|v| some(v, &id));
            let mut label = assertion_label(as_is, w);
            if label == Label::Sensitive {
                if let (Some(b), Some(v)) = (as_is, v) {
                    label = if regressed(b, v) { Label::Regressed } else { Label::NoChange };
                }
            }
            AssertionRow { overlap: overlap_of(&id), id, as_is, without: w, variant: v, label }
        })
        .collect()
}

/// Whether the variant is worth running: some assertion is sensitive (and, when
/// `require_overlap`, checks something the item names).
fn wants_variant(rows: &[AssertionRow], require_overlap: bool) -> bool {
    rows.iter().any(|r| r.label.sensitive() && (!require_overlap || !r.overlap.is_empty()))
}

/// How one covering test came out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TestStatus {
    /// The variant regressed at least one sensitive assertion.
    Regressed,
    /// No sensitive assertion regressed.
    NoChange,
    /// The test cannot vouch for the item.
    CannotVouch { reason: String },
}

/// The per-test result of a [`PruneReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestOutcome {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    #[serde(flatten)]
    pub status: TestStatus,
    /// Whole-test passes per arm.
    pub base: Option<Count>,
    pub without: Option<Count>,
    pub variant: Option<Count>,
    pub assertions: Vec<AssertionRow>,
}

impl TestOutcome {
    fn cannot(t: &TestRef, reason: String) -> Self {
        TestOutcome {
            test: t.test_path.clone(),
            name: t.name.clone(),
            status: TestStatus::CannotVouch { reason },
            base: None,
            without: None,
            variant: None,
            assertions: Vec::new(),
        }
    }
}

/// Judge one test from its runs (`without` / `variant` are `None` when skipped). Only
/// sensitive assertions count; with `require_overlap`, only those that check something the
/// item names.
pub fn judge(
    test: &TestRef,
    base: &[RunRecord],
    without: Option<&[RunRecord]>,
    variant: Option<&[RunRecord]>,
    overlap_of: &dyn Fn(&str) -> Vec<String>,
    require_overlap: bool,
) -> TestOutcome {
    let rows = rows(base, without, variant, overlap_of);
    let count = |r: &[RunRecord]| (!r.is_empty()).then(|| Count::of(r));
    let mut out = TestOutcome {
        test: test.test_path.clone(),
        name: test.name.clone(),
        status: TestStatus::NoChange,
        base: count(base),
        without: without.and_then(count),
        variant: variant.and_then(count),
        assertions: Vec::new(),
    };
    let excluded = || rows.iter().filter_map(|r| r.exclusion()).collect::<Vec<_>>().join("; ");
    let cannot = |reason: String| TestStatus::CannotVouch { reason: format!("cannot vouch: {reason}") };
    out.status = if rows.is_empty() {
        cannot("the test has no assertions".into())
    } else if rows.iter().all(|r| matches!(r.label, Label::FailingAsIs | Label::Flaky)) {
        cannot(excluded())
    } else if without.is_none() {
        cannot("without-context runs not made".into())
    } else if !rows.iter().any(|r| r.label.sensitive()) {
        cannot(format!("no assertion detects its steering ({})", excluded()))
    } else if !wants_variant(&rows, require_overlap) {
        let sens: Vec<&str> = rows.iter().filter(|r| r.label.sensitive()).map(|r| r.id.as_str()).collect();
        let over_rows: Vec<&AssertionRow> = rows.iter().filter(|r| !r.overlap.is_empty()).collect();
        let detail = if over_rows.is_empty() {
            "no assertion checks anything the item names".to_string()
        } else {
            let mut d: Vec<String> = over_rows
                .iter()
                .map(|r| r.exclusion().unwrap_or_else(|| format!("assertion {} is {}", r.id, r.label.text())))
                .collect();
            d.dedup();
            d.join("; ")
        };
        cannot(format!(
            "no sensitive assertion checks anything the item names (sensitive: {}; {detail})",
            sens.join(", ")
        ))
    } else if variant.is_none() {
        cannot("variant not run".into())
    } else if rows.iter().any(|r| r.label == Label::Regressed) {
        TestStatus::Regressed
    } else {
        TestStatus::NoChange
    };
    out.assertions = rows;
    out
}

/// Pass counts of one assertion, as-is and in the variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionCounts {
    pub assertion: String,
    pub base: Count,
    pub variant: Count,
}

/// A test whose sensitive assertions did not regress, with their measured counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoChange {
    pub test: PathBuf,
    /// The sensitive assertions compared.
    pub assertions: Vec<AssertionCounts>,
}

/// The verdict for one item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// A sensitive assertion regressed without the item.
    Needed { test: PathBuf, regressed: Vec<AssertionCounts> },
    /// At least one test vouched, and no sensitive assertion regressed.
    NoChangeDetected { tests: Vec<NoChange>, runs: u32 },
    /// No test could vouch for the item.
    Unverified { reason: String },
}

/// `(a, b): variant 2/2 vs as-is 2/2`, or per assertion when the counts differ.
fn counts_phrase(a: &[AssertionCounts]) -> String {
    let ids: Vec<&str> = a.iter().map(|c| c.assertion.as_str()).collect();
    match a.first() {
        Some(f) if a.iter().all(|c| c.base == f.base && c.variant == f.variant) => {
            format!("({}): variant {} vs as-is {}", ids.join(", "), f.variant, f.base)
        }
        _ => {
            let per: Vec<String> =
                a.iter().map(|c| format!("{}: variant {} vs as-is {}", c.assertion, c.variant, c.base)).collect();
            format!("({})", per.join(", "))
        }
    }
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
                [t] => format!("no change detected in sensitive assertions {}", counts_phrase(&t.assertions)),
                _ => {
                    let per: Vec<String> = tests
                        .iter()
                        .map(|t| format!("{} {}", t.test.display(), counts_phrase(&t.assertions)))
                        .collect();
                    format!("no change detected in sensitive assertions of {} tests: {}", tests.len(), per.join("; "))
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
    let counts = |o: &TestOutcome, pred: fn(Label) -> bool| -> Vec<AssertionCounts> {
        o.assertions
            .iter()
            .filter(|a| pred(a.label))
            .filter_map(|a| Some(AssertionCounts { assertion: a.id.clone(), base: a.as_is?, variant: a.variant? }))
            .collect()
    };
    if let Some(o) = outcomes.iter().find(|o| o.status == TestStatus::Regressed) {
        return Verdict::Needed { test: o.test.clone(), regressed: counts(o, |l| l == Label::Regressed) };
    }
    let vouched: Vec<NoChange> = outcomes
        .iter()
        .filter(|o| o.status == TestStatus::NoChange)
        .map(|o| NoChange { test: o.test.clone(), assertions: counts(o, |l| l == Label::NoChange) })
        .collect();
    if !vouched.is_empty() {
        return Verdict::NoChangeDetected { tests: vouched, runs };
    }
    let reasons: Vec<String> = outcomes
        .iter()
        .map(|o| match &o.status {
            TestStatus::CannotVouch { reason } => format!("{}: {reason}", o.test.display()),
            _ => o.test.display().to_string(),
        })
        .collect();
    Verdict::Unverified { reason: reasons.join("; ") }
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
pub fn repo_relative(root: &Path, cwd: &Path, p: &Path) -> PathBuf {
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

/// Which tests a prune runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Selection {
    /// Covering tests with a sensitive-or-unmeasured assertion that overlaps the item.
    #[default]
    Overlap,
    /// Every covering test (`--all-tests`).
    All,
    /// These tests (repo-relative; `--test`).
    Tests(Vec<PathBuf>),
}

impl Selection {
    fn name(&self) -> &'static str {
        match self {
            Selection::Overlap => "overlap",
            Selection::All => "all",
            Selection::Tests(_) => "explicit",
        }
    }
}

/// Settings of one prune.
#[derive(Debug, Clone)]
pub struct PruneOptions {
    /// Runs per arm.
    pub runs: u32,
    /// `--model` override.
    pub model: Option<String>,
    /// Runner config: test discovery and `defaults:`.
    pub config: Config,
    /// Read and append the run ledger (and migrate the old cache). `false` keeps results in
    /// memory only.
    pub persist: bool,
    /// Which tests to run.
    pub selection: Selection,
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStats {
    /// Runs executed by this invocation.
    pub new_runs: u32,
    /// Runs reused from the ledger (or the old cache).
    pub reused_runs: u32,
    /// Reused runs by the command that made them (`run`, `check`, `prune`).
    pub reused_by_source: BTreeMap<String, u32>,
    /// Session tokens of the new runs (only those whose log was readable).
    pub tokens_used: u64,
}

impl RunStats {
    fn reuse(&mut self, sources: impl IntoIterator<Item = String>) {
        for s in sources {
            self.reused_runs += 1;
            *self.reused_by_source.entry(s).or_default() += 1;
        }
    }
}

/// A covering test that selection left out, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedTest {
    pub test: PathBuf,
    pub name: String,
    pub reason: String,
}

/// The result of `aptitude prune` for one item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub target: Target,
    #[serde(flatten)]
    pub verdict: Verdict,
    /// Runs per arm.
    pub runs: u32,
    /// `overlap` (default), `all` (`--all-tests`) or `explicit` (`--test`).
    pub selection: String,
    pub tests: Vec<TestOutcome>,
    /// Covering tests not run (default selection only).
    pub skipped: Vec<SkippedTest>,
    pub savings: Savings,
    pub stats: RunStats,
    /// Tests that could not be loaded during coverage.
    pub warnings: Vec<String>,
    /// The distinctive terms the item names (code spans, flags, commands, paths, quoted
    /// strings), lowercased; see [`item_terms`].
    #[serde(default)]
    pub item_terms: Vec<String>,
    /// The subset of `item_terms` that the considered tests' assertions mention. Computed
    /// before any runs; empty means no assertion looks at anything the item names.
    #[serde(default)]
    pub assertion_overlap: Vec<String>,
}

impl PruneReport {
    /// One-line summary: [`Verdict::summary`], plus, for "no change detected", a note when
    /// no assertion of the tests mentions anything the item names.
    pub fn summary(&self) -> String {
        let base = self.verdict.summary();
        if !matches!(self.verdict, Verdict::NoChangeDetected { .. }) || !self.assertion_overlap.is_empty() {
            return base;
        }
        if self.item_terms.is_empty() {
            format!(
                "{base} — this item names no code, flags, commands or quoted strings, so aptitude \
                 cannot tell whether these tests' assertions check it"
            )
        } else {
            format!(
                "{base} — no assertion in these tests mentions anything this item names ({}); \
                 the tests may not exercise it",
                fmt_terms(&self.item_terms)
            )
        }
    }
}

/// Up to five terms in backticks, then `…`.
fn fmt_terms(terms: &[String]) -> String {
    let mut parts: Vec<String> = terms.iter().take(5).map(|t| format!("`{t}`")).collect();
    if terms.len() > 5 {
        parts.push("…".into());
    }
    parts.join(", ")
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

/// Each YAML assertion's overlap with the item's terms, keyed by its `id:` (`None` for
/// assertions without one, whose run ids are their descriptions).
pub struct AssertionTerms {
    per: Vec<(Option<String>, Vec<String>)>,
}

impl AssertionTerms {
    /// Overlap of every assertion of `test` with `terms`.
    pub fn new(test: &Test, terms: &[String]) -> Self {
        AssertionTerms {
            per: test.assertions.iter().map(|a| (a.id.clone(), overlap(terms, &assertion_texts_of(a)))).collect(),
        }
    }

    /// The overlap of the assertion that reported run id `run_id`: by `id:` (sub-assertions
    /// are `<id>.<suffix>`); an id-less assertion's run id cannot be told apart, so it gets
    /// the union of the id-less assertions' overlaps.
    pub fn of(&self, run_id: &str) -> Vec<String> {
        if let Some((_, o)) = self.per.iter().find(|(id, _)| id.as_deref().is_some_and(|id| id_matches(id, run_id))) {
            return o.clone();
        }
        let mut out: Vec<String> = Vec::new();
        for (_, o) in self.per.iter().filter(|(id, _)| id.is_none()) {
            for t in o {
                if !out.contains(t) {
                    out.push(t.clone());
                }
            }
        }
        out
    }

    /// Rows for assertions no run has reported yet (labels unknown).
    fn unmeasured(&self, seen: &[AssertionRow]) -> Vec<AssertionRow> {
        let named = |r: &AssertionRow| self.per.iter().any(|(i, _)| i.as_deref().is_some_and(|i| id_matches(i, &r.id)));
        let idless_seen = seen.iter().any(|r| !named(r));
        self.per
            .iter()
            .enumerate()
            .filter(|(_, (id, _))| match id {
                Some(id) => !seen.iter().any(|r| id_matches(id, &r.id)),
                None => !idless_seen,
            })
            .map(|(i, (id, o))| AssertionRow {
                id: id.clone().unwrap_or_else(|| format!("(assertion {}, no id)", i + 1)),
                as_is: None,
                without: None,
                variant: None,
                label: Label::Unknown,
                overlap: o.clone(),
            })
            .collect()
    }
}

/// Whether run id `run_id` was reported by the assertion with `id:` `yaml_id` (itself, or a
/// sub-assertion `<id>.<suffix>`).
fn id_matches(yaml_id: &str, run_id: &str) -> bool {
    run_id == yaml_id || run_id.strip_prefix(yaml_id).is_some_and(|r| r.starts_with('.'))
}

/// Everything a test needs before its runs: the loaded test, the variant's workspace
/// transforms, the arm keys and each assertion's overlap with the item.
struct TestSetup {
    tref: TestRef,
    test: Test,
    test_opts: TestOptions,
    test_path: PathBuf,
    variant_transforms: Vec<Transform>,
    /// Keys of the base, without and variant arms (indexed by `RunKind as usize`).
    keys: [ArmKey; 3],
    terms: AssertionTerms,
}

impl TestSetup {
    /// Reusable runs of each arm (at most `n`), with their sources.
    fn reusable(&self, store: &Store, n: usize) -> [Vec<(RunRecord, String)>; 3] {
        [store.runs(&self.keys[0], n), store.runs(&self.keys[1], n), store.runs(&self.keys[2], n)]
    }

    /// Per-assertion rows from complete arms only (an incomplete arm counts as not run),
    /// plus unknown rows for assertions no run has reported.
    fn prior_rows(&self, have: &[Vec<(RunRecord, String)>; 3], n: usize) -> Vec<AssertionRow> {
        let complete = |v: &Vec<(RunRecord, String)>| -> Option<Vec<RunRecord>> {
            (v.len() >= n).then(|| v.iter().map(|(r, _)| r.clone()).collect())
        };
        let (b, w, v) = (complete(&have[0]), complete(&have[1]), complete(&have[2]));
        let mut rows = match &b {
            Some(b) => rows(b, w.as_deref(), v.as_deref(), &|id| self.terms.of(id)),
            None => Vec::new(),
        };
        rows.extend(self.terms.unmeasured(&rows));
        rows
    }
}

/// Why `rows` do not select their test, or `None` when one is sensitive-or-unmeasured and
/// overlaps the item.
fn not_selected(rows: &[AssertionRow], item_terms: &[String]) -> Option<String> {
    if rows.iter().any(|r| r.label.selectable() && !r.overlap.is_empty()) {
        return None;
    }
    if item_terms.is_empty() {
        return Some("the item names no code, flags, commands or quoted strings to match".into());
    }
    let over: Vec<String> = rows.iter().filter(|r| !r.overlap.is_empty()).filter_map(|r| r.exclusion()).collect();
    Some(if over.is_empty() {
        "no assertion checks anything the item names".into()
    } else {
        format!("its overlapping assertions cannot vouch ({})", over.join("; "))
    })
}

/// The tests a prune considers: the named ones, or those covering the item's source.
fn candidates(root: &Path, opts: &PruneOptions, covering: &[TestRef]) -> Result<Vec<TestRef>> {
    match &opts.selection {
        Selection::Tests(paths) => paths
            .iter()
            .map(|p| {
                let test = crate::yaml::load_test(&root.join(p))
                    .with_context(|| format!("Failed to load test {}", p.display()))?;
                Ok(TestRef { test_path: p.clone(), name: test.name })
            })
            .collect(),
        _ => Ok(covering.to_vec()),
    }
}

/// [`overlap`] of the item's terms with every candidate's assertions, in term order.
fn union_overlap(setups: &[TestSetup], terms: &[String]) -> Vec<String> {
    terms
        .iter()
        .filter(|t| setups.iter().any(|s| s.terms.per.iter().any(|(_, o)| o.contains(t))))
        .cloned()
        .collect()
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
    let item_terms = item_terms(item);
    let n = opts.runs as usize;

    let mut report = PruneReport {
        target: Target { id: item.id.clone(), source: item.source.clone(), lines: item.lines, text: item.text.clone() },
        verdict: Verdict::Unverified { reason: format!("no aptitude test covers {}", item.source.display()) },
        runs: opts.runs,
        selection: opts.selection.name().into(),
        tests: Vec::new(),
        skipped: Vec::new(),
        savings: savings(model, item),
        stats: RunStats::default(),
        warnings,
        item_terms,
        assertion_overlap: Vec::new(),
    };
    let tests = candidates(&root, opts, cov.covers(&item.source))?;
    if tests.is_empty() {
        return Ok(report);
    }

    let mut store = Store::open(&root, opts.persist);
    let mut setups = Vec::new();
    for t in &tests {
        match setup_test(model, &root, item, t, &report.item_terms, opts)? {
            Ok(s) => setups.push(s),
            Err(reason) => report.tests.push(TestOutcome::cannot(t, format!("cannot vouch: {reason}"))),
        }
    }
    report.assertion_overlap = union_overlap(&setups, &report.item_terms);

    let require_overlap = opts.selection == Selection::Overlap;
    let mut selected = Vec::new();
    for s in setups {
        if require_overlap {
            let rows = s.prior_rows(&s.reusable(&store, n), n);
            if let Some(reason) = not_selected(&rows, &report.item_terms) {
                report.skipped.push(SkippedTest { test: s.tref.test_path.clone(), name: s.tref.name.clone(), reason });
                continue;
            }
        }
        selected.push(s);
    }
    if selected.is_empty() && !report.skipped.is_empty() {
        report.verdict = Verdict::Unverified { reason: nothing_selected_reason(&report.item_terms, report.tests.len()) };
        return Ok(report);
    }

    for s in &selected {
        let outcome = run_test(item, s, opts, require_overlap, runner, &mut store, &mut report.stats, progress)?;
        report.tests.push(outcome);
    }
    report.verdict = decide(&report.tests, opts.runs);
    Ok(report)
}

/// The fact stated when default selection leaves nothing to run.
fn nothing_selected_reason(item_terms: &[String], unrunnable: usize) -> String {
    let what = if item_terms.is_empty() {
        "the item names no code, flags, commands or quoted strings, so no assertion can be matched to it".to_string()
    } else {
        format!(
            "no covering test has a sensitive or unmeasured assertion that checks anything the item names ({})",
            fmt_terms(item_terms)
        )
    };
    let other = if unrunnable > 0 { format!("; {unrunnable} other covering test(s) cannot vouch") } else { String::new() };
    format!("{what}{other}; nothing was run (--all-tests runs every covering test, --test <path> picks one)")
}

/// Load test `t` and work out its runs for `item`; `Err(reason)` when the test cannot vouch
/// for the item whatever its runs show.
fn setup_test(
    model: &SteeringModel,
    root: &Path,
    item: &Item,
    t: &TestRef,
    item_terms: &[String],
    opts: &PruneOptions,
) -> Result<std::result::Result<TestSetup, String>> {
    let test_path = root.join(&t.test_path);
    let (test, test_opts) = crate::yaml::load_test_with_options(&test_path)?;
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    if test_opts.fixture.is_none() {
        return Ok(Err("has no `fixture:`, so it cannot run without its steering".into()));
    }
    if test_opts.context.is_empty() {
        return Ok(Err("declares no `context:`, so it cannot run without its steering".into()));
    }
    let Some(ws_rel) = edit::workspace_path_for(&test_opts, test_dir, &root.join(&item.source)) else {
        return Ok(Err(format!("does not copy {} into its workspace", item.source.display())));
    };
    let variant_transforms =
        edit::variant_transforms(model, root, &item.id, &Edit::Remove { item: item.id.clone() }, &ws_rel)?;

    let settings = resolved_settings(&opts.config, &test_opts, opts.model.as_deref());
    let steering = steering_hash(&test_path, &test_opts, &settings);
    let model_name = settings.model.clone().unwrap_or_else(|| "default".into());
    let item_k = item_key(item);
    let key = |kind: RunKind| ArmKey {
        test_path: t.test_path.clone(),
        arm: kind.arm(&item.id),
        steering_hash: format!("{steering:08x}"),
        model: settings.model.clone(),
        legacy_key: cache_key(&t.test_path, &model_name, &kind_hash(kind, steering, &item_k)),
    };
    let keys = [key(RunKind::Base), key(RunKind::Without), key(RunKind::Variant)];
    let terms = AssertionTerms::new(&test, item_terms);
    Ok(Ok(TestSetup { tref: t.clone(), test, test_opts, test_path, variant_transforms, keys, terms }))
}

#[allow(clippy::too_many_arguments)]
fn run_test(
    item: &Item,
    setup: &TestSetup,
    opts: &PruneOptions,
    require_overlap: bool,
    runner: &dyn Runner,
    store: &mut Store,
    stats: &mut RunStats,
    progress: &dyn Fn(&str),
) -> Result<TestOutcome> {
    let mut arm = |kind: RunKind| -> Result<Vec<RunRecord>> {
        let transforms: &[Transform] = if kind == RunKind::Variant { &setup.variant_transforms } else { &[] };
        let job = RunJob {
            test: &setup.test,
            test_opts: &setup.test_opts,
            test_path: &setup.test_path,
            kind,
            extra_transforms: transforms,
            model: opts.model.as_deref(),
        };
        ensure_runs(store, setup, kind, opts.runs, runner, &job, stats, progress)
    };
    let ov = |id: &str| setup.terms.of(id);
    let t = &setup.tref;
    let _ = item;

    let base = arm(RunKind::Base)?;
    if !rows(&base, None, None, &ov).iter().any(|r| r.label == Label::Unknown) {
        return Ok(judge(t, &base, None, None, &ov, require_overlap));
    }
    let without = arm(RunKind::Without)?;
    if !wants_variant(&rows(&base, Some(&without), None, &ov), require_overlap) {
        return Ok(judge(t, &base, Some(&without), None, &ov, require_overlap));
    }
    let variant = arm(RunKind::Variant)?;
    Ok(judge(t, &base, Some(&without), Some(&variant), &ov, require_overlap))
}

/// Make sure `n` runs of `kind` exist, reusing ledger records and running only the missing
/// ones (up to [`PARALLEL_RUNS`] at a time). Every new run is appended to the ledger.
/// Returns the most recent `n` runs.
#[allow(clippy::too_many_arguments)]
fn ensure_runs(
    store: &mut Store,
    setup: &TestSetup,
    kind: RunKind,
    n: u32,
    runner: &dyn Runner,
    job: &RunJob,
    stats: &mut RunStats,
    progress: &dyn Fn(&str),
) -> Result<Vec<RunRecord>> {
    let n = n as usize;
    let key = &setup.keys[kind as usize];
    let t = &setup.tref;
    store.migrate(key, &t.name)?;
    let have = store.runs(key, n);
    stats.reuse(have.iter().map(|(_, s)| s.clone()));
    let skills = context_skills(&setup.test_opts);
    let mut done = have.len();
    while done < n {
        let batch = (n - done).min(PARALLEL_RUNS);
        progress(&format!(
            "{}: {}, runs {}-{} of {n}",
            t.test_path.display(),
            kind.describe(),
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
        let mut first_err = None;
        for r in results {
            match r {
                Ok(report) => {
                    let rec = RunRecord::from_report(&report);
                    let invoked = read_log(&report).map(|l| skills_in_log(&l)).unwrap_or_default();
                    let skill_invoked = (!skills.is_empty()).then(|| {
                        invoked.iter().any(|i| skills.iter().any(|s| crate::trigger::skill_matches(i, s)))
                    });
                    stats.new_runs += 1;
                    stats.tokens_used += rec.tokens.unwrap_or(0);
                    store.add(ledger::RunRecord {
                        v: ledger::VERSION,
                        ts: now(),
                        source: SOURCE.into(),
                        test_path: key.test_path.clone(),
                        test_name: t.name.clone(),
                        arm: key.arm.clone(),
                        steering_hash: key.steering_hash.clone(),
                        model: key.model.clone(),
                        session_log: report.session_log_path.clone(),
                        passed: rec.passed,
                        assertions: rec.assertions,
                        skill_invoked,
                        skills_invoked: invoked,
                        tokens: rec.tokens,
                    })?;
                    done += 1;
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e.context(format!("{}: {} run failed", t.test_path.display(), kind.describe())));
        }
    }
    Ok(store.runs(key, n).into_iter().map(|(r, _)| r).collect())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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

fn fmt_count(c: &Option<Count>) -> String {
    c.map(|c| c.to_string()).unwrap_or_else(|| "-".into())
}

/// `  <test row>` then one indented row per assertion: as-is, without, variant, label and
/// the item terms it checks.
fn render_rows(s: &mut String, test: &Path, counts: [&Option<Count>; 3], state: &str, rows: &[AssertionRow]) {
    s.push_str(&format!(
        "  {:<44}  {:>5}  {:>7}  {:>7}  {state}\n",
        test.display(),
        fmt_count(counts[0]),
        fmt_count(counts[1]),
        fmt_count(counts[2])
    ));
    for r in rows {
        let over = if r.overlap.is_empty() { String::new() } else { format!("  checks {}", fmt_terms(&r.overlap)) };
        s.push_str(&format!(
            "      {:<40}  {:>5}  {:>7}  {:>7}  {}{over}\n",
            r.id,
            fmt_count(&r.as_is),
            fmt_count(&r.without),
            fmt_count(&r.variant),
            r.label.text()
        ));
    }
}

fn table_head(last: &str) -> String {
    format!("\n  {:<44}  as-is  without  variant  {last}\n", "test / assertion")
}

fn render_skipped(s: &mut String, skipped: &[SkippedTest]) {
    if skipped.is_empty() {
        return;
    }
    s.push_str("\n  not selected (no sensitive or unmeasured assertion overlaps the item):\n");
    for k in skipped {
        s.push_str(&format!("    {}: {}\n", k.test.display(), k.reason));
    }
}

fn render_reuse(stats: &RunStats) -> String {
    if stats.reused_by_source.is_empty() {
        return format!("{} reused", stats.reused_runs);
    }
    let per: Vec<String> = stats.reused_by_source.iter().map(|(k, v)| format!("{v} from {k}")).collect();
    format!("{} reused from the ledger ({})", stats.reused_runs, per.join(", "))
}

/// Text rendering of a report.
pub fn render_text(r: &PruneReport) -> String {
    let mut s = String::new();
    let (a, b) = r.target.lines;
    let loc = if a == b { format!("{}:{a}", r.target.source.display()) } else { format!("{}:{a}-{b}", r.target.source.display()) };
    s.push_str(&format!("{loc}  {}\n", first_line(&r.target.text)));
    s.push_str(&format!("  {}\n", r.summary()));
    let overlap_in_summary =
        matches!(r.verdict, Verdict::NoChangeDetected { .. }) && r.assertion_overlap.is_empty();
    if (!r.tests.is_empty() || !r.skipped.is_empty()) && !overlap_in_summary {
        s.push_str(&format!("  {}\n", overlap_line(&r.item_terms, &r.assertion_overlap)));
    }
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
        s.push_str(&table_head("result"));
        for t in &r.tests {
            let state = match &t.status {
                TestStatus::Regressed => "regressed".to_string(),
                TestStatus::NoChange => "no change".to_string(),
                TestStatus::CannotVouch { reason } => reason.clone(),
            };
            render_rows(&mut s, &t.test, [&t.base, &t.without, &t.variant], &state, &t.assertions);
        }
    }
    render_skipped(&mut s, &r.skipped);
    if let Verdict::Unverified { .. } = r.verdict {
        if r.tests.is_empty() && r.skipped.is_empty() {
            s.push_str(&add_test_hint(&r.target.source));
        }
    }
    for w in &r.warnings {
        s.push_str(&format!("  warning: {w}\n"));
    }
    s.push_str(&format!("\n  runs: {} new, {}", r.stats.new_runs, render_reuse(&r.stats)));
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
// Assertion overlap (computed before any runs)
// ---------------------------------------------------------------------------

/// Words too common to tell what an item teaches.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "any", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from",
    "has", "have", "if", "in", "into", "is", "it", "its", "no", "not", "of", "on", "or", "so",
    "that", "the", "their", "then", "there", "these", "this", "to", "use", "was", "we", "when",
    "with", "you", "your", "true", "false", "null", "none", "todo", "e.g", "i.e", "etc",
];

/// What kind of thing a term names (decides the assertion stub `--suggest-test` writes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermKind {
    /// A command-line flag (`--at`, `-v`).
    Flag,
    /// A file or directory path the item refers to.
    Path,
    /// A quoted phrase of several words.
    Phrase,
    /// A word from a code span, a command or a script name.
    Word,
}

/// Lowercased tokens of `s`: runs of `[A-Za-z0-9_.-/]`, trimmed of leading and trailing
/// `.` / `/` (and trailing `-`), dropping stopwords, pure numbers and 1-character tokens.
fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/')))
        .map(|t| t.trim_matches(|c| c == '.' || c == '/').trim_end_matches('-').to_lowercase())
        .filter(|t| {
            t.chars().count() >= 2
                && t.chars().any(|c| c.is_ascii_alphabetic())
                && !t.chars().all(|c| c == '-')
                && !STOPWORDS.contains(&t.as_str())
        })
        .collect()
}

/// The distinctive terms of `item`, with their kind, in order of appearance: words of code
/// spans and fenced code, flags anywhere in the text, the item's command / script / path
/// references, and quoted strings. Plain prose words are not terms.
pub fn classified_terms(item: &Item) -> Vec<(String, TermKind)> {
    use crate::steering::RefKind;
    let mut out: Vec<(String, TermKind)> = Vec::new();
    let mut add = |t: String, k: TermKind| {
        if !out.iter().any(|(o, _)| *o == t) {
            out.push((t, k));
        }
    };
    let word_kind = |t: &str| {
        if t.starts_with('-') {
            TermKind::Flag
        } else {
            TermKind::Word
        }
    };

    // Code: fenced blocks, then inline spans outside them. `<placeholders>` are not terms.
    let placeholder = regex::Regex::new(r"<[^<>\s][^<>]*>").expect("valid regex");
    let mut prose = String::new();
    let mut in_fence = false;
    for line in item.text.lines() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            for t in tokens(&placeholder.replace_all(line, " ")) {
                let k = word_kind(&t);
                add(t, k);
            }
        } else {
            prose.push_str(line);
            prose.push('\n');
        }
    }
    let span = regex::Regex::new(r"`([^`\n]+)`").expect("valid regex");
    for c in span.captures_iter(&prose) {
        for t in tokens(&placeholder.replace_all(&c[1], " ")) {
            let k = word_kind(&t);
            add(t, k);
        }
    }
    let flag = regex::Regex::new(r"(?:^|[\s(\[,])(--?[A-Za-z][A-Za-z0-9-]*)").expect("valid regex");
    for c in flag.captures_iter(&prose) {
        add(c[1].to_lowercase(), TermKind::Flag);
    }
    for r in &item.refs {
        let kind = match r.kind {
            RefKind::Path => TermKind::Path,
            RefKind::Script | RefKind::Command | RefKind::MakeTarget | RefKind::NpmScript | RefKind::Skill => {
                TermKind::Word
            }
            RefKind::Url => continue,
        };
        let v = r.value.trim().trim_matches('/').to_lowercase();
        if tokens(&v).is_empty() {
            continue;
        }
        if v.contains(char::is_whitespace) {
            for t in tokens(&v) {
                let k = word_kind(&t);
                add(t, k);
            }
        } else if kind == TermKind::Path || v.contains('/') {
            // Keep a path whole: overlap also matches its file name.
            add(v, TermKind::Path);
        } else {
            add(v, kind);
        }
    }
    // A quote may wrap onto the next line: match on the prose with line breaks as spaces.
    let one_line = prose.replace('\n', " ");
    let quoted = regex::Regex::new(r#""([^"]{2,80})"|“([^”]{2,80})”"#).expect("valid regex");
    for c in quoted.captures_iter(&one_line) {
        let q = c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()).unwrap_or("");
        let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
        let q = q.as_str();
        let toks = tokens(q);
        match toks.len() {
            0 => {}
            1 => add(toks[0].clone(), word_kind(&toks[0])),
            _ => add(q.trim().to_lowercase(), TermKind::Phrase),
        }
    }
    out
}

/// The distinctive terms of `item` (see [`classified_terms`]).
pub fn item_terms(item: &Item) -> Vec<String> {
    classified_terms(item).into_iter().map(|(t, _)| t).collect()
}

/// Every string an assertion of `test` checks (see [`assertion_texts_of`]).
pub fn assertion_texts(test: &Test) -> Vec<String> {
    test.assertions.iter().flat_map(assertion_texts_of).collect()
}

/// Every string assertion `a` checks: tool names, parameter patterns (all call forms and
/// ordering references), file globs and patterns, `in_agent`, and stdout review text.
pub fn assertion_texts_of(a: &Assertion) -> Vec<String> {
    let mut out = Vec::new();
    let params = |out: &mut Vec<String>, p: Option<&std::collections::HashMap<String, String>>| {
        if let Some(p) = p {
            out.extend(p.values().cloned());
        }
    };
    if let Some(t) = &a.tool {
        out.extend(t.as_vec().into_iter().cloned());
    }
    params(&mut out, a.params.as_ref());
    params(&mut out, a.first_call_params.as_ref());
    params(&mut out, a.last_call_params.as_ref());
    for p in a.nth_call_params.iter().flat_map(|m| m.values()) {
        params(&mut out, Some(p));
    }
    for o in [&a.called_after, &a.called_before].into_iter().flatten() {
        out.extend(o.tool().as_vec().into_iter().cloned());
        params(&mut out, o.params());
    }
    if let Some(s) = &a.stdout {
        out.push(s.review.clone());
    }
    out.extend(
        [&a.file_changed, &a.file_unchanged, &a.file_read, &a.file_not_read, &a.in_agent]
            .into_iter()
            .flatten()
            .cloned(),
    );
    if let Some(fc) = &a.file_contains {
        out.push(fc.path.clone());
        out.push(fc.pattern.clone());
    }
    out
}

/// The terms of `terms` that `texts` (assertion strings) mention. A single-word term matches
/// an assertion token (regex escapes like `\.` are undone first, and path tokens also count
/// by each segment); a path also matches by its file name; a phrase or path matches as a
/// substring, and a phrase also by any of its words of 6+ letters (a quoted example such as
/// "passport reminder" is checked by an assertion on `passport`).
pub fn overlap(terms: &[String], texts: &[String]) -> Vec<String> {
    // Regex class escapes (`\b`, `\s`, ...) separate words; escaped punctuation is literal.
    let class = regex::Regex::new(r"\\[bBsSdDwWAzZ]").expect("valid regex");
    let lowered: Vec<String> = texts
        .iter()
        .map(|t| {
            class.replace_all(t, " ").replace("\\.", ".").replace("\\-", "-").replace("\\/", "/").to_lowercase()
        })
        .collect();
    let mut vocab = std::collections::HashSet::new();
    for t in &lowered {
        for tok in tokens(t) {
            if tok.contains('/') {
                vocab.extend(tok.split('/').filter(|s| !s.is_empty()).map(str::to_string));
            }
            vocab.insert(tok);
        }
    }
    terms
        .iter()
        .filter(|term| {
            if term.contains(char::is_whitespace) || term.contains('/') {
                let base = term.rsplit('/').next().unwrap_or(term);
                lowered.iter().any(|t| t.contains(term.as_str()))
                    || (!base.contains(' ') && vocab.contains(base))
                    || (term.contains(' ')
                        && !term.contains('/')
                        && tokens(term).iter().any(|w| w.chars().filter(char::is_ascii_alphabetic).count() >= 6 && vocab.contains(w)))
            } else {
                vocab.contains(term.as_str())
            }
        })
        .cloned()
        .collect()
}

/// [`overlap`] of `terms` with the assertions of `tests` (repo-relative, under `root`).
/// Tests that fail to load are skipped (coverage already warned about them).
pub fn assertion_overlap(root: &Path, tests: &[TestRef], terms: &[String]) -> Vec<String> {
    let mut texts = Vec::new();
    for t in tests {
        if let Ok(test) = crate::yaml::load_test(&root.join(&t.test_path)) {
            texts.extend(assertion_texts(&test));
        }
    }
    overlap(terms, &texts)
}

fn overlap_line(terms: &[String], overlap: &[String]) -> String {
    if terms.is_empty() {
        "assertion overlap: the item names no code, flags, commands or quoted strings".into()
    } else if overlap.is_empty() {
        format!("assertion overlap: none (the item names {})", fmt_terms(terms))
    } else {
        format!("assertion overlap: {} (of {} terms the item names)", fmt_terms(overlap), terms.len())
    }
}

// ---------------------------------------------------------------------------
// --dry-run
// ---------------------------------------------------------------------------

/// One considered test in a [`PrunePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTest {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    /// Why the test cannot vouch for the item, known before any runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cannot_vouch: Option<String>,
    /// Why default selection leaves the test out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_selected: Option<String>,
    /// Reusable passes / runs per arm (at most `runs` of them).
    pub base: Option<Count>,
    pub without: Option<Count>,
    pub variant: Option<Count>,
    /// Per-assertion state from complete reusable arms.
    pub assertions: Vec<AssertionRow>,
    /// Most new runs this test needs (fewer if no assertion turns out sensitive).
    pub planned_runs: u32,
}

/// What `aptitude prune --dry-run` reports: coverage, selection, reusable runs, overlap and
/// run count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunePlan {
    pub target: Target,
    /// Runs per arm.
    pub runs: u32,
    /// `overlap`, `all` or `explicit`.
    pub selection: String,
    pub tests: Vec<PlannedTest>,
    pub item_terms: Vec<String>,
    pub assertion_overlap: Vec<String>,
    /// Most new agent runs a real prune would start.
    pub planned_runs: u32,
    /// Runs a real prune would reuse from the ledger.
    pub reused_runs: u32,
    /// Reusable runs by the command that made them.
    pub reused_by_source: BTreeMap<String, u32>,
    /// Set when default selection leaves nothing to run: the fact a real prune would state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nothing_to_run: Option<String>,
    pub warnings: Vec<String>,
}

/// Plan the experiment for `item_id` without running anything (and without writing the
/// ledger or migrating the old cache).
pub fn plan(model: &SteeringModel, root: &Path, item_id: &str, opts: &PruneOptions) -> Result<PrunePlan> {
    if opts.runs == 0 {
        bail!("--runs must be at least 1");
    }
    let root = root.canonicalize().with_context(|| format!("Repo root not found: {}", root.display()))?;
    let item = model.item(item_id).with_context(|| format!("no item with id `{item_id}`"))?;
    let (cov, warnings) = coverage::build(&root, &opts.config, model)?;
    let item_terms = item_terms(item);
    let tests = candidates(&root, opts, cov.covers(&item.source))?;
    let store = Store::open(&root, opts.persist);
    let n = opts.runs as usize;
    let require_overlap = opts.selection == Selection::Overlap;

    let mut planned = Vec::new();
    let mut setups = Vec::new();
    let mut stats = RunStats::default();
    for t in &tests {
        let mut p = PlannedTest {
            test: t.test_path.clone(),
            name: t.name.clone(),
            cannot_vouch: None,
            not_selected: None,
            base: None,
            without: None,
            variant: None,
            assertions: Vec::new(),
            planned_runs: 0,
        };
        let setup = match setup_test(model, &root, item, t, &item_terms, opts) {
            Ok(Ok(s)) => s,
            Ok(Err(reason)) => {
                p.cannot_vouch = Some(reason);
                planned.push(p);
                continue;
            }
            Err(e) => {
                p.cannot_vouch = Some(format!("{e:#}"));
                planned.push(p);
                continue;
            }
        };
        let have = setup.reusable(&store, n);
        let some = |r: &[(RunRecord, String)]| {
            (!r.is_empty()).then(|| Count::of(&r.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>()))
        };
        (p.base, p.without, p.variant) = (some(&have[0]), some(&have[1]), some(&have[2]));
        p.assertions = setup.prior_rows(&have, n);
        if require_overlap {
            p.not_selected = not_selected(&p.assertions, &item_terms);
        }
        if p.not_selected.is_none() {
            let missing = |i: usize| (n - have[i].len()) as u32;
            let ov = |id: &str| setup.terms.of(id);
            let recs = |i: usize| have[i].iter().map(|(r, _)| r.clone()).collect::<Vec<_>>();
            p.planned_runs = if have[0].len() < n {
                missing(0) + missing(1) + missing(2)
            } else if !rows(&recs(0), None, None, &ov).iter().any(|r| r.label == Label::Unknown) {
                0
            } else if have[1].len() < n {
                missing(1) + missing(2)
            } else if wants_variant(&rows(&recs(0), Some(&recs(1)), None, &ov), require_overlap) {
                missing(2)
            } else {
                0
            };
            stats.reuse(have.iter().flatten().map(|(_, s)| s.clone()));
        }
        planned.push(p);
        setups.push(setup);
    }
    let nothing_to_run = (require_overlap
        && !planned.is_empty()
        && planned.iter().all(|p| p.cannot_vouch.is_some() || p.not_selected.is_some())
        && planned.iter().any(|p| p.not_selected.is_some()))
    .then(|| nothing_selected_reason(&item_terms, planned.iter().filter(|p| p.cannot_vouch.is_some()).count()));
    Ok(PrunePlan {
        target: Target { id: item.id.clone(), source: item.source.clone(), lines: item.lines, text: item.text.clone() },
        runs: opts.runs,
        selection: opts.selection.name().into(),
        planned_runs: planned.iter().map(|p| p.planned_runs).sum(),
        reused_runs: stats.reused_runs,
        reused_by_source: stats.reused_by_source,
        tests: planned,
        assertion_overlap: union_overlap(&setups, &item_terms),
        item_terms,
        nothing_to_run,
        warnings,
    })
}

/// Text rendering of a [`PrunePlan`].
pub fn render_plan_text(p: &PrunePlan) -> String {
    let mut s = String::new();
    let (a, b) = p.target.lines;
    let loc = if a == b { format!("{}:{a}", p.target.source.display()) } else { format!("{}:{a}-{b}", p.target.source.display()) };
    s.push_str(&format!("{loc}  {}\n", first_line(&p.target.text)));
    s.push_str("  dry run: nothing was run\n");
    if p.tests.is_empty() {
        s.push_str(&format!("  coverage: no aptitude test covers {}\n", p.target.source.display()));
        s.push_str(&add_test_hint(&p.target.source));
    } else {
        let sel = match p.selection.as_str() {
            "all" => "every covering test (--all-tests)",
            "explicit" => "the tests named with --test",
            _ => "covering tests with a sensitive or unmeasured assertion that overlaps the item",
        };
        s.push_str(&format!("  tests: {} considered; selection: {sel}\n", p.tests.len()));
        s.push_str(&format!("  {}\n", overlap_line(&p.item_terms, &p.assertion_overlap)));
        s.push_str(&table_head("state"));
        for t in &p.tests {
            let state = match (&t.cannot_vouch, &t.not_selected) {
                (Some(r), _) => format!("cannot vouch: {r}"),
                (None, Some(r)) => format!("not selected: {r}"),
                (None, None) => format!("selected, up to {} new run(s)", t.planned_runs),
            };
            render_rows(&mut s, &t.test, [&t.base, &t.without, &t.variant], &state, &t.assertions);
        }
    }
    for w in &p.warnings {
        s.push_str(&format!("  warning: {w}\n"));
    }
    if let Some(why) = &p.nothing_to_run {
        s.push_str(&format!("\n  nothing to run: {why}\n"));
    }
    let stats = RunStats {
        reused_runs: p.reused_runs,
        reused_by_source: p.reused_by_source.clone(),
        ..RunStats::default()
    };
    s.push_str(&format!(
        "\n  planned: up to {} new runs ({} per arm), {}\n",
        p.planned_runs,
        p.runs,
        render_reuse(&stats)
    ));
    s
}

// ---------------------------------------------------------------------------
// --suggest-test
// ---------------------------------------------------------------------------

/// `s` as a double-quoted YAML scalar.
fn yaml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Most assertion stubs a suggested test gets.
const MAX_STUBS: usize = 8;

/// A test YAML skeleton for `item_id` (no LLM): the first covering test's agent, fixture,
/// `context:` and `agent_args`, a TODO name and prompt, and one assertion stub per term the
/// item names. Without a covering test, the context entry is a TODO copying the item's file.
pub fn suggest_test(model: &SteeringModel, root: &Path, item_id: &str, config: &Config) -> Result<String> {
    let root = root.canonicalize().with_context(|| format!("Repo root not found: {}", root.display()))?;
    let item = model.item(item_id).with_context(|| format!("no item with id `{item_id}`"))?;
    let (cov, _) = coverage::build(&root, config, model)?;
    let covering = cov.covers(&item.source).first().cloned();
    let (a, b) = item.lines;
    let loc = if a == b { format!("{}:{a}", item.source.display()) } else { format!("{}:{a}-{b}", item.source.display()) };

    let mut y = format!("# Suggested by `aptitude prune --suggest-test` for {loc} ({}).\n", item.id);
    y.push_str("# Fill in the TODOs. The test must pass as-is and fail with `aptitude run --without-context`.\n");
    let loaded = covering.as_ref().and_then(|t| {
        crate::yaml::load_test_with_options(&root.join(&t.test_path)).ok().map(|(test, o)| (t, test, o))
    });
    match &loaded {
        Some((t, ..)) => y.push_str(&format!(
            "# Save it next to {} so the fixture and context paths below resolve.\n",
            t.test_path.display()
        )),
        None => y.push_str(&format!(
            "# No test covers {} yet: save it as tests/<name>/test.aptitude.yaml.\n",
            item.source.display()
        )),
    }
    y.push_str(&format!("name: {}\n", yaml_str(&format!("TODO: the behavior {loc} asks for"))));
    y.push_str(&format!("prompt: {}\n", yaml_str(&format!("TODO: a task where {loc} matters"))));
    match &loaded {
        Some((_, test, o)) => {
            if let Some(agent) = &test.agent {
                y.push_str(&format!("agent: {}\n", yaml_str(agent)));
            }
            if let Some(f) = &o.fixture {
                y.push_str(&format!("fixture: {}\n", yaml_str(&f.to_string_lossy())));
            }
            if !o.context.is_empty() {
                y.push_str("context:\n");
                for e in &o.context {
                    let line = match e {
                        ContextEntry::Path(p) => yaml_str(&p.to_string_lossy()),
                        ContextEntry::Replace { path, without } => format!(
                            "{{ path: {}, without: {} }}",
                            yaml_str(&path.to_string_lossy()),
                            yaml_str(&without.to_string_lossy())
                        ),
                        ContextEntry::From { path, from } => format!(
                            "{{ path: {}, from: {} }}",
                            yaml_str(&path.to_string_lossy()),
                            yaml_str(&from.to_string_lossy())
                        ),
                    };
                    y.push_str(&format!("  - {line}\n"));
                }
            }
            if !o.agent_args.is_empty() {
                let args: Vec<String> = o.agent_args.iter().map(|a| yaml_str(a)).collect();
                y.push_str(&format!("agent_args: [{}]\n", args.join(", ")));
            }
        }
        None => {
            let skill_dir = model
                .source(&item.source)
                .filter(|s| matches!(s.kind, SourceKind::Skill | SourceKind::SkillFile))
                .and_then(|_| item.source.parent());
            let (ws, src) = match skill_dir {
                Some(dir) => (
                    format!(".claude/skills/{}", dir.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()),
                    dir.display().to_string(),
                ),
                None => (
                    item.source.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                    item.source.display().to_string(),
                ),
            };
            y.push_str("fixture: \"./fixture\"\n");
            y.push_str("context:\n");
            y.push_str(&format!(
                "  - {{ path: {}, from: {} }}\n",
                yaml_str(&ws),
                yaml_str(&format!("TODO: relative path to {src}"))
            ));
        }
    }
    y.push_str("assertions:\n");
    let terms = classified_terms(item);
    if terms.is_empty() {
        y.push_str("  # The item names no code, flags, commands or quoted strings: assert on what it asks for.\n");
        y.push_str("  - tool: Bash\n    params: { command: \"TODO\" }\n");
    }
    for (term, kind) in terms.iter().take(MAX_STUBS) {
        y.push_str(&format!("  # from `{term}`\n"));
        match kind {
            TermKind::Flag | TermKind::Word => {
                y.push_str(&format!("  - tool: Bash\n    params: {{ command: {} }}\n", yaml_str(term)))
            }
            TermKind::Path => y.push_str(&format!("  - file_read: {}   # or file_changed\n", yaml_str(term))),
            TermKind::Phrase => y.push_str(&format!(
                "  - stdout:\n      review: {}\n",
                yaml_str(&format!("TODO: the reply should reflect \"{term}\""))
            )),
        }
    }
    if terms.len() > MAX_STUBS {
        y.push_str(&format!("  # {} more terms not shown\n", terms.len() - MAX_STUBS));
    }
    Ok(y)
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

    /// `n` runs of two assertions: `a` passes `pa` of them, `b` passes `pb`.
    fn recs2(pa: u32, pb: u32, n: u32) -> Vec<RunRecord> {
        (0..n).map(|i| rec(i < pa && i < pb, &[("a", i < pa), ("b", i < pb)])).collect()
    }

    fn tref(p: &str) -> TestRef {
        TestRef { test_path: p.into(), name: p.into() }
    }

    fn c(passed: u32, runs: u32) -> Count {
        Count { passed, runs }
    }

    fn no_overlap(_: &str) -> Vec<String> {
        Vec::new()
    }

    #[test]
    fn label_thresholds() {
        let l = |b, w| assertion_label(Some(b), Some(w));
        // Proportional bars for larger n: base >= ceil(0.8 n), without fails >= max(2, ceil(n/2)).
        assert_eq!(l(c(8, 10), c(5, 10)), Label::Sensitive);
        assert_eq!(l(c(7, 10), c(0, 10)), Label::Flaky);
        assert_eq!(l(c(10, 10), c(6, 10)), Label::Undetected);
        assert_eq!(l(c(5, 6), c(3, 6)), Label::Sensitive);
        assert_eq!(l(c(4, 6), c(0, 6)), Label::Flaky);
        assert_eq!(l(c(5, 5), c(3, 5)), Label::Undetected);
        assert_eq!(l(c(4, 5), c(2, 5)), Label::Sensitive);
        // 3 <= n <= 5: base >= n-1, without fails >= 2.
        assert_eq!(l(c(3, 3), c(0, 3)), Label::Sensitive);
        assert_eq!(l(c(2, 3), c(1, 3)), Label::Sensitive);
        assert_eq!(l(c(1, 3), c(0, 3)), Label::Flaky);
        assert_eq!(l(c(3, 3), c(2, 3)), Label::Undetected);
        assert_eq!(l(c(4, 5), c(3, 5)), Label::Undetected);
        // n < 3: all or nothing.
        assert_eq!(l(c(2, 2), c(0, 2)), Label::Sensitive);
        assert_eq!(l(c(1, 2), c(0, 2)), Label::Flaky);
        assert_eq!(l(c(2, 2), c(1, 2)), Label::Undetected);
        assert_eq!(l(c(1, 1), c(0, 1)), Label::Sensitive);
        // Never passing as-is is a broken test, not a flaky one.
        assert_eq!(l(c(0, 2), c(0, 2)), Label::FailingAsIs);
        assert_eq!(l(c(0, 10), c(0, 10)), Label::FailingAsIs);
        // Incomplete arms are unknown.
        assert_eq!(assertion_label(None, None), Label::Unknown);
        assert_eq!(assertion_label(Some(c(0, 0)), None), Label::Unknown);
        assert_eq!(assertion_label(Some(c(2, 2)), None), Label::Unknown);
        assert_eq!(assertion_label(Some(c(0, 2)), None), Label::FailingAsIs);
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
        let j = |t: &TestRef, b: &[RunRecord], w: &[RunRecord], v: &[RunRecord]| {
            judge(t, b, Some(w), Some(v), &no_overlap, false)
        };
        // Needed.
        let o = j(&t, &recs(3, 3), &recs(0, 3), &recs(0, 3));
        assert_eq!(o.status, TestStatus::Regressed);
        match decide(&[o], 3) {
            Verdict::Needed { test, regressed } => {
                assert_eq!(test, PathBuf::from("tests/a.yaml"));
                assert_eq!(regressed, vec![AssertionCounts { assertion: "a".into(), base: c(3, 3), variant: c(0, 3) }]);
            }
            v => panic!("{v:?}"),
        }
        // No change, worded as measured.
        let o = j(&t, &recs(3, 3), &recs(0, 3), &recs(3, 3));
        let v = decide(std::slice::from_ref(&o), 3);
        assert_eq!(v.summary(), "no change detected in sensitive assertions (a): variant 3/3 vs as-is 3/3");
        assert!(!v.summary().contains("not needed"));
        // Two sensitive assertions with the same counts share one phrase.
        let o2 = j(&t, &recs2(2, 2, 2), &recs2(0, 0, 2), &recs2(2, 2, 2));
        assert_eq!(
            decide(&[o2], 2).summary(),
            "no change detected in sensitive assertions (a, b): variant 2/2 vs as-is 2/2"
        );
        // Different counts are listed per assertion; several tests are listed per test.
        let o3 = j(&tref("tests/c.yaml"), &recs(2, 3), &recs(0, 3), &recs(1, 3));
        assert_eq!(o3.status, TestStatus::NoChange);
        let v = decide(&[o.clone(), o3], 3);
        assert_eq!(
            v.summary(),
            "no change detected in sensitive assertions of 2 tests: tests/a.yaml (a): variant 3/3 vs as-is 3/3; \
             tests/c.yaml (a): variant 1/3 vs as-is 2/3"
        );
        // A regressing test wins over a no-change one.
        let r = j(&tref("tests/b.yaml"), &recs(3, 3), &recs(0, 3), &recs(1, 3));
        assert!(matches!(decide(&[o, r], 3), Verdict::Needed { .. }));
    }

    #[test]
    fn per_assertion_sensitivity() {
        let t = tref("tests/a.yaml");
        // `b` always fails as-is: excluded and reported, but `a` still vouches.
        let o = judge(&t, &recs2(2, 0, 2), Some(&recs2(0, 0, 2)), Some(&recs2(2, 0, 2)), &no_overlap, false);
        assert_eq!(o.status, TestStatus::NoChange, "{o:?}");
        let labels: Vec<Label> = o.assertions.iter().map(|r| r.label).collect();
        assert_eq!(labels, [Label::NoChange, Label::FailingAsIs]);
        assert_eq!(o.assertions[1].exclusion().unwrap(), "assertion b fails as-is 0/2 (fix the test)");
        assert_eq!(decide(&[o], 2).summary(), "no change detected in sensitive assertions (a): variant 2/2 vs as-is 2/2");

        // `b` regresses only in its own row; `a` (undetected) does not count.
        let o = judge(&t, &recs2(2, 2, 2), Some(&recs2(2, 0, 2)), Some(&recs2(2, 0, 2)), &no_overlap, false);
        assert_eq!(o.status, TestStatus::Regressed);
        assert_eq!(o.assertions[0].label, Label::Undetected);
        assert_eq!(o.assertions[1].label, Label::Regressed);

        // Only failing assertions: the test cannot vouch, and says which and why.
        let o = judge(&t, &recs2(0, 1, 2), None, None, &no_overlap, false);
        let TestStatus::CannotVouch { reason } = &o.status else { panic!("{o:?}") };
        assert_eq!(
            reason,
            "cannot vouch: assertion a fails as-is 0/2 (fix the test); assertion b is flaky: passes 1/2 as-is"
        );
        let Verdict::Unverified { reason } = decide(&[o], 2) else { panic!() };
        assert!(reason.starts_with("tests/a.yaml: cannot vouch: assertion a fails as-is 0/2 (fix the test)"), "{reason}");

        // With overlap required, a sensitive assertion that checks nothing the item names
        // does not vouch, and the overlapping one's state is given.
        let ov = |id: &str| if id == "b" { vec!["pnpm".to_string()] } else { vec![] };
        let o = judge(&t, &recs2(2, 2, 2), Some(&recs2(0, 2, 2)), None, &ov, true);
        let TestStatus::CannotVouch { reason } = &o.status else { panic!("{o:?}") };
        assert!(
            reason.contains("no sensitive assertion checks anything the item names (sensitive: a; assertion b passes 2/2 without context"),
            "{reason}"
        );
    }

    #[test]
    fn unverified_reasons() {
        let t = tref("tests/a.yaml");
        // Flaky base.
        let flaky = judge(&t, &recs(1, 3), None, None, &no_overlap, false);
        let Verdict::Unverified { reason } = decide(&[flaky], 3) else { panic!() };
        assert!(reason.contains("assertion a is flaky: passes 1/3 as-is"), "{reason}");
        // Does not detect its steering.
        let blind = judge(&t, &recs(3, 3), Some(&recs(3, 3)), None, &no_overlap, false);
        let Verdict::Unverified { reason } = decide(&[blind], 3) else { panic!() };
        assert!(reason.contains("no assertion detects its steering (assertion a passes 3/3 without context"), "{reason}");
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

    const TEST_A: &str = "name: A\nprompt: p\nfixture: fixture\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nassertions: []\n";

    /// A tiny repo: CLAUDE.md, one test copying it in, optionally a second test.
    fn repo(extra_test: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(&r.join("CLAUDE.md"), CLAUDE_MD);
        write(&r.join("tests/a/fixture/package.json"), "{}");
        write(&r.join("tests/a/t.aptitude.yaml"), TEST_A);
        if let Some(y) = extra_test {
            write(&r.join("tests/b/fixture/x"), "x");
            write(&r.join("tests/b/t.aptitude.yaml"), y);
        }
        dir
    }

    /// Stub runner: assertion `uses-pnpm` passes unless the pnpm rule is absent; `extra`
    /// assertions report fixed results in every arm.
    struct Stub {
        calls: AtomicUsize,
        kinds: Mutex<Vec<RunKind>>,
        /// Base / without results.
        base_pass: bool,
        without_pass: bool,
        extra: Vec<(&'static str, bool)>,
    }

    impl Stub {
        fn new(base_pass: bool, without_pass: bool) -> Self {
            Stub { calls: AtomicUsize::new(0), kinds: Mutex::new(vec![]), base_pass, without_pass, extra: vec![] }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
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
            let mut assertions =
                vec![AssertionReport { id: "uses-pnpm".into(), description: "d".into(), passed, message: None }];
            for (id, p) in &self.extra {
                assertions.push(AssertionReport { id: id.to_string(), description: "d".into(), passed: *p, message: None });
            }
            Ok(TestReport { name: "A".into(), assertions, ..Default::default() })
        }
    }

    /// In-memory, every covering test.
    fn opts(runs: u32) -> PruneOptions {
        PruneOptions {
            runs,
            model: Some("haiku".into()),
            config: Config::default(),
            persist: false,
            selection: Selection::All,
        }
    }

    /// Ledger-backed, with `selection`.
    fn opts_with(runs: u32, selection: Selection) -> PruneOptions {
        PruneOptions { persist: true, selection, ..opts(runs) }
    }

    #[test]
    fn prune_needed_and_no_change() {
        let dir = repo(None);
        let m = model(dir.path());
        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &opts(3), &stub, &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::Needed { .. }), "{r:?}");
        assert_eq!(stub.calls(), 9);
        assert_eq!(r.savings, Savings { tokens: 5, per: SavingsUnit::Session });

        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(3), &stub, &|_| {}).unwrap();
        let want = NoChange {
            test: "tests/a/t.aptitude.yaml".into(),
            assertions: vec![AssertionCounts { assertion: "uses-pnpm".into(), base: c(3, 3), variant: c(3, 3) }],
        };
        assert_eq!(r.verdict, Verdict::NoChangeDetected { tests: vec![want], runs: 3 });
        let text = render_text(&r);
        assert!(text.contains("no change detected in sensitive assertions (uses-pnpm): variant 3/3 vs as-is 3/3"), "{text}");
        assert!(text.contains("CLAUDE.md:4  - Write clean code."), "{text}");
        assert!(text.contains("      uses-pnpm"), "{text}");
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["verdict"], "no_change_detected");
        assert_eq!(json["tests"][0]["status"], "no_change");
        assert_eq!(json["tests"][0]["assertions"][0]["label"], "no_change");
    }

    #[test]
    fn prune_skips_runs_for_insensitive_tests() {
        let dir = repo(None);
        let m = model(dir.path());
        // Failing as-is: only the base arm runs, and the report says to fix the test.
        let stub = Stub::new(false, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2), &stub, &|_| {}).unwrap();
        let Verdict::Unverified { reason } = &r.verdict else { panic!("{r:?}") };
        assert!(reason.contains("cannot vouch: assertion uses-pnpm fails as-is 0/2 (fix the test)"), "{reason}");
        assert!(!reason.contains("flaky"), "{reason}");
        assert_eq!(*stub.kinds.lock().unwrap(), vec![RunKind::Base; 2]);
        // Steering not detected: base and without run, variant does not.
        let stub = Stub::new(true, true);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2), &stub, &|_| {}).unwrap();
        assert!(matches!(&r.verdict, Verdict::Unverified { reason } if reason.contains("does not detect")), "{r:?}");
        assert_eq!(stub.calls(), 4);
        // One always-failing assertion no longer blocks the test.
        let mut stub = Stub::new(true, false);
        stub.extra = vec![("broken", false)];
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2), &stub, &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::NoChangeDetected { .. }), "{r:?}");
        let text = render_text(&r);
        assert!(text.contains("broken") && text.contains("failing as-is"), "{text}");
    }

    #[test]
    fn prune_unverified_without_coverage_or_workspace_copy() {
        // No test covers the source.
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("CLAUDE.md"), CLAUDE_MD);
        let m = model(dir.path());
        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &opts(2), &stub, &|_| {}).unwrap();
        assert_eq!(r.verdict, Verdict::Unverified { reason: "no aptitude test covers CLAUDE.md".into() });
        assert!(render_text(&r).contains("from: <relative path to CLAUDE.md>"));
        assert_eq!(stub.calls(), 0);

        // Covered, but the test has no fixture, so it cannot run without its steering.
        let dir = tempfile::tempdir().unwrap();
        let r0 = dir.path();
        write(&r0.join("CLAUDE.md"), CLAUDE_MD);
        write(
            &r0.join("tests/a/t.aptitude.yaml"),
            "name: A\nprompt: p\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nassertions: []\n",
        );
        let m = model(r0);
        let r = prune(&m, r0, "CLAUDE.md#slugkit/pnpm", &opts(2), &stub, &|_| {}).unwrap();
        let Verdict::Unverified { reason } = &r.verdict else { panic!("{r:?}") };
        assert!(reason.contains("has no `fixture:`"), "{reason}");
        assert_eq!(stub.calls(), 0);
    }

    #[test]
    fn ledger_reuse_and_extend() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let all = |n| opts_with(n, Selection::All);
        let stub = Stub::new(true, false);
        let r = prune(&m, &root, "CLAUDE.md#slugkit/filler", &all(2), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 6);
        assert_eq!((r.stats.new_runs, r.stats.reused_runs), (6, 0));
        let led = ledger::read(&root);
        assert_eq!(led.len(), 6);
        assert!(led.iter().all(|r| r.source == "prune" && r.model.as_deref() == Some("haiku")));
        assert_eq!(led[0].arm, Arm::AsIs);
        assert_eq!(led[0].assertions, vec![AssertionResult { id: "uses-pnpm".into(), passed: true }]);
        assert_eq!(led[5].arm, Arm::Variant { item_id: "CLAUDE.md#slugkit/filler".into() });

        // Rerun: everything reused.
        let stub = Stub::new(true, false);
        let r2 = prune(&m, &root, "CLAUDE.md#slugkit/filler", &all(2), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 0);
        assert_eq!(r2.verdict, r.verdict);
        assert_eq!(r2.stats.reused_by_source, BTreeMap::from([("prune".to_string(), 6)]));
        assert!(render_text(&r2).contains("runs: 0 new, 6 reused from the ledger (6 from prune)"));

        // --runs 3: one extra run per arm.
        let stub = Stub::new(true, false);
        let r3 = prune(&m, &root, "CLAUDE.md#slugkit/filler", &all(3), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);
        assert_eq!((r3.stats.new_runs, r3.stats.reused_runs), (3, 6));

        // A different item reuses as-is/without, runs only its variant.
        let stub = Stub::new(true, false);
        prune(&m, &root, "CLAUDE.md#slugkit/pnpm", &all(3), &stub, &|_| {}).unwrap();
        assert_eq!(*stub.kinds.lock().unwrap(), vec![RunKind::Variant; 3]);

        // An `aptitude run` record of the same experiment counts too.
        let mut from_run = ledger::read(&root)[0].clone();
        from_run.source = "run".into();
        ledger::append(&root, &from_run).unwrap();
        let stub = Stub::new(true, false);
        let r4 = prune(&m, &root, "CLAUDE.md#slugkit/filler", &all(3), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 0);
        assert_eq!(r4.stats.reused_by_source.get("run"), Some(&1));

        // Other model: nothing reused.
        let stub = Stub::new(true, false);
        let o = PruneOptions { model: Some("sonnet".into()), ..all(1) };
        prune(&m, &root, "CLAUDE.md#slugkit/filler", &o, &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);

        // Editing the steering invalidates every arm.
        write(&root.join("CLAUDE.md"), &format!("{CLAUDE_MD}- More.\n"));
        let stub = Stub::new(true, false);
        prune(&m, &root, "CLAUDE.md#slugkit/filler", &all(1), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);
    }

    #[test]
    fn old_cache_is_migrated_into_the_ledger() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let o = opts_with(2, Selection::All);
        // Work out the old keys of this test's arms.
        let item = m.item("CLAUDE.md#slugkit/filler").unwrap();
        let t = tref("tests/a/t.aptitude.yaml");
        let s = setup_test(&m, &root, item, &t, &[], &o).unwrap().unwrap();
        let run = |p| RunRecord { passed: p, assertions: vec![AssertionResult { id: "uses-pnpm".into(), passed: p }], tokens: Some(7) };
        let mut cache = Cache { version: 1, entries: BTreeMap::new() };
        for (k, p) in [(0, true), (1, false)] {
            cache.entries.insert(
                s.keys[k].legacy_key.clone(),
                CacheEntry { test: t.test_path.clone(), kind: "x".into(), runs: vec![run(p), run(p)] },
            );
        }
        cache.entries.insert("ffffffff".into(), CacheEntry::default());
        write(&root.join(CACHE_PATH), &serde_json::to_string(&cache).unwrap());

        // A dry run counts them without moving anything.
        let p = plan(&m, &root, &item.id, &o).unwrap();
        assert_eq!((p.reused_runs, p.planned_runs), (4, 2));
        assert!(ledger::read(&root).is_empty());

        let stub = Stub::new(true, false);
        let r = prune(&m, &root, &item.id, &o, &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 2);
        assert_eq!((r.stats.new_runs, r.stats.reused_runs), (2, 4));
        let led = ledger::read(&root);
        assert_eq!(led.len(), 6);
        assert_eq!(led.iter().filter(|r| r.session_log.is_none() && r.tokens == Some(7)).count(), 4);
        // Migrated entries are gone from the old file; the unrelated one stays.
        let left: Cache = serde_json::from_str(&std::fs::read_to_string(root.join(CACHE_PATH)).unwrap()).unwrap();
        assert_eq!(left.entries.keys().collect::<Vec<_>>(), ["ffffffff"]);
    }

    #[test]
    fn selection_by_overlap_all_and_explicit() {
        let checks_pnpm = "name: B\nprompt: p\nfixture: fixture\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\n\
             assertions:\n  - id: uses-pnpm\n    tool: Bash\n    params: { command: \"^pnpm install\" }\n";
        let dir = repo(Some(checks_pnpm));
        let root = dir.path().canonicalize().unwrap();
        write(&root.join("CLAUDE.md"), "# slugkit\n\n- Use `pnpm`.\n- Write clean code.\n");
        let mut m = model(&root);
        m.items[1].text = "- Use `pnpm`.".into();

        // Default: only tests/b (its assertion names `pnpm`) runs; tests/a is skipped.
        let stub = Stub::new(true, false);
        let r = prune(&m, &root, "CLAUDE.md#slugkit/pnpm", &opts_with(1, Selection::Overlap), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);
        assert_eq!(r.tests.len(), 1);
        assert_eq!(r.tests[0].test, PathBuf::from("tests/b/t.aptitude.yaml"));
        assert_eq!(r.tests[0].assertions[0].overlap, ["pnpm"]);
        assert_eq!(r.skipped.len(), 1);
        assert_eq!(r.skipped[0].reason, "no assertion checks anything the item names");
        assert!(matches!(r.verdict, Verdict::Needed { .. }), "{r:?}");

        // Nothing overlaps: say so and stop before running.
        let stub = Stub::new(true, false);
        let r = prune(&m, &root, "CLAUDE.md#slugkit/filler", &opts_with(1, Selection::Overlap), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 0);
        let Verdict::Unverified { reason } = &r.verdict else { panic!("{r:?}") };
        assert!(reason.contains("nothing was run (--all-tests runs every covering test"), "{reason}");
        let text = render_text(&r);
        assert!(text.contains("not selected"), "{text}");
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &opts_with(1, Selection::Overlap)).unwrap();
        assert!(p.nothing_to_run.is_some() && p.planned_runs == 0, "{p:?}");
        assert!(render_plan_text(&p).contains("nothing to run:"));

        // Once the ledger shows the overlapping assertion is undetected, the test is not
        // selected for another item that names `pnpm` either.
        let mut blind = Stub::new(true, true);
        blind.extra = vec![];
        let o_b = opts_with(1, Selection::Tests(vec!["tests/b/t.aptitude.yaml".into()]));
        prune(&m, &root, "CLAUDE.md#slugkit/pnpm", &PruneOptions { model: Some("opus".into()), ..o_b.clone() }, &blind, &|_| {})
            .unwrap();
        assert_eq!(blind.calls(), 2);
        let p = plan(
            &m,
            &root,
            "CLAUDE.md#slugkit/pnpm",
            &PruneOptions { model: Some("opus".into()), ..opts_with(1, Selection::Overlap) },
        )
        .unwrap();
        let b = p.tests.iter().find(|t| t.test.ends_with("b/t.aptitude.yaml")).unwrap();
        assert!(b.not_selected.as_deref().unwrap().contains("passes 1/1 without context"), "{b:?}");

        // --all-tests runs both; --test runs only the named one.
        let stub = Stub::new(true, false);
        let r = prune(&m, &root, "CLAUDE.md#slugkit/filler", &opts(1), &stub, &|_| {}).unwrap();
        assert_eq!((r.tests.len(), stub.calls()), (2, 6));
        let stub = Stub::new(true, false);
        let o = PruneOptions { selection: Selection::Tests(vec!["tests/a/t.aptitude.yaml".into()]), ..opts(1) };
        let r = prune(&m, &root, "CLAUDE.md#slugkit/filler", &o, &stub, &|_| {}).unwrap();
        assert_eq!((r.tests.len(), stub.calls()), (1, 3));
        assert_eq!(r.selection, "explicit");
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
            selection: "all".into(),
            tests: vec![],
            skipped: vec![],
            savings: Savings { tokens: 5, per: SavingsUnit::Session },
            stats: RunStats::default(),
            warnings: vec![],
            item_terms: vec![],
            assertion_overlap: vec![],
        }
    }

    fn bullet(text: &str, refs: Vec<crate::steering::Ref>) -> Item {
        let mut i = item("CLAUDE.md#x/y", 3, text);
        i.refs = refs;
        i
    }

    fn cmd_ref(value: &str, kind: crate::steering::RefKind) -> crate::steering::Ref {
        crate::steering::Ref {
            kind,
            value: value.into(),
            line: 3,
            in_fence: false,
            qualifier: None,
            resolved: crate::steering::Resolved::Unknown,
        }
    }

    #[test]
    fn item_terms_pick_code_flags_refs_and_quotes() {
        use crate::steering::RefKind;
        let i = bullet(
            "- Add a reminder with `remind add` and pass --at for the time; run `scripts/notify.sh`.\n  Write \"the prompt as an instruction\", not a question.",
            vec![cmd_ref("scripts/notify.sh", RefKind::Script), cmd_ref("README.md", RefKind::Path)],
        );
        let terms = classified_terms(&i);
        let names: Vec<&str> = terms.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            names,
            ["remind", "add", "scripts/notify.sh", "--at", "readme.md", "the prompt as an instruction"]
        );
        assert!(terms.contains(&("--at".into(), TermKind::Flag)));
        assert!(terms.contains(&("readme.md".into(), TermKind::Path)));
        assert!(terms.contains(&("the prompt as an instruction".into(), TermKind::Phrase)));
        // Plain prose names nothing.
        assert!(item_terms(&bullet("- Write clean code.", vec![])).is_empty());
        // Fenced code counts; stopwords and numbers do not.
        let fenced = bullet("Example:\n```\nremind add --at 3pm \"call mom\"\n```", vec![]);
        assert_eq!(item_terms(&fenced), ["remind", "add", "--at", "3pm", "call", "mom"]);
    }

    #[test]
    fn overlap_matches_tokens_paths_and_phrases() {
        let terms: Vec<String> =
            ["add", "--at", "scripts/notify.sh", "the prompt as an instruction", "remind"].map(String::from).into();
        // Regex params: `^pnpm (add|install)` names `add`; `--at\s` names `--at`.
        let texts = vec!["^pnpm (add|install)".to_string(), "--at\\s+\\d".to_string()];
        assert_eq!(overlap(&terms, &texts), ["add", "--at"]);
        // A path matches whole, by file name (escaped), or not at all.
        assert_eq!(overlap(&terms, &["notify\\.sh".to_string()]), ["scripts/notify.sh"]);
        assert_eq!(overlap(&terms, &["bash scripts/notify.sh".to_string()]), ["scripts/notify.sh"]);
        // Phrases match as substrings, case-insensitively; partial words do not match.
        assert_eq!(
            overlap(&terms, &["Should write The prompt as an instruction".to_string()]),
            ["the prompt as an instruction"]
        );
        assert!(overlap(&terms, &["address reminders".to_string()]).is_empty());
        // `\b` and friends separate words rather than gluing onto them.
        let pnpm: Vec<String> = vec!["pnpm".into(), "test".into()];
        assert_eq!(overlap(&pnpm, &["\\bpnpm (run )?test\\b".to_string()]), ["pnpm", "test"]);
        // Placeholders in code are not terms.
        let i = bullet("- Run scripts with `pnpm <script>` (e.g. `pnpm test`).", vec![]);
        assert_eq!(item_terms(&i), ["pnpm", "test"]);
        // A quote wrapped onto the next line is one phrase (not the text between two quotes).
        let i = bullet(
            "**Write the prompt as an instruction.** \"Check the passport expiry date and start the\nrenewal\" is useful; \"passport reminder\" is not.",
            vec![],
        );
        assert_eq!(item_terms(&i), ["check the passport expiry date and start the renewal", "passport reminder"]);
        // A phrase also matches by a 6+ letter word an assertion names; short words do not.
        let t = item_terms(&i);
        assert_eq!(overlap(&t, &["local_routine\\.py[\\s\\S]*(?i)(passport|birthday)".to_string()]), t);
        assert!(overlap(&t, &["make check".to_string()]).is_empty());
    }

    #[test]
    fn assertion_texts_cover_every_form() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.aptitude.yaml");
        write(
            &p,
            "name: T\nprompt: p\nassertions:\n  - tool: Bash\n    params: { command: \"remind add\" }\n  - tool: [Edit, Write]\n    called: false\n    called_after: { tool: Bash, params: { command: \"make check\" } }\n  - file_read: \"docs/**\"\n  - file_contains: { path: README.md, pattern: \"v0\\\\.5\" }\n  - stdout:\n      review: \"mentions the deadline\"\n",
        );
        let test = crate::yaml::load_test(&p).unwrap();
        let texts = assertion_texts(&test);
        for want in ["Bash", "remind add", "Edit", "make check", "docs/**", "README.md", "v0\\.5", "mentions the deadline"] {
            assert!(texts.iter().any(|t| t == want), "{want} missing from {texts:?}");
        }
    }

    #[test]
    fn no_change_without_overlap_says_so() {
        let dir = repo(None);
        let mut m = model(dir.path());
        m.items[2].text = "- Pass --at to `remind add`.".into();
        write(&dir.path().join("CLAUDE.md"), "# slugkit\n\n- Use pnpm.\n- Pass --at to `remind add`.\n");
        let stub = Stub::new(true, false);
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(1), &stub, &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::NoChangeDetected { .. }), "{r:?}");
        assert_eq!(r.item_terms, ["remind", "add", "--at"]);
        assert!(r.assertion_overlap.is_empty());
        let text = render_text(&r);
        assert!(
            text.contains(
                "— no assertion in these tests mentions anything this item names (`remind`, `add`, `--at`); \
                 the tests may not exercise it"
            ),
            "{text}"
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["assertion_overlap"], serde_json::json!([]));
        assert_eq!(json["item_terms"][2], "--at");

        // With an assertion naming `remind`, the summary is the plain verdict plus an overlap line.
        write(
            &dir.path().join("tests/a/t.aptitude.yaml"),
            "name: A\nprompt: p\nfixture: fixture\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nassertions:\n  - tool: Bash\n    params: { command: \"^remind\" }\n",
        );
        let r = prune(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(1), &stub, &|_| {}).unwrap();
        assert_eq!(r.assertion_overlap, ["remind"]);
        let text = render_text(&r);
        assert!(!text.contains("may not exercise"), "{text}");
        assert!(text.contains("assertion overlap: `remind` (of 3 terms the item names)"), "{text}");
    }

    #[test]
    fn dry_run_reports_reuse_without_running() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let o = opts_with(2, Selection::All);
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &o).unwrap();
        assert_eq!((p.planned_runs, p.reused_runs), (6, 0));
        assert!(!ledger::path(&root).exists(), "a dry run must not write the ledger");

        // After a real prune of another item, as-is and without are in the ledger and
        // sensitive: only the variant is left to run.
        let stub = Stub::new(true, false);
        prune(&m, &root, "CLAUDE.md#slugkit/pnpm", &o, &stub, &|_| {}).unwrap();
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &o).unwrap();
        assert_eq!((p.planned_runs, p.reused_runs), (2, 4));
        assert_eq!(p.tests[0].assertions[0].label, Label::Sensitive);
        assert_eq!(p.tests[0].base, Some(c(2, 2)));
        let text = render_plan_text(&p);
        assert!(text.contains("dry run: nothing was run"), "{text}");
        assert!(text.contains("planned: up to 2 new runs (2 per arm), 4 reused from the ledger (4 from prune)"), "{text}");

        // A failing as-is assertion needs no more runs.
        let stub = Stub::new(false, false);
        let o3 = PruneOptions { model: Some("sonnet".into()), ..o.clone() };
        prune(&m, &root, "CLAUDE.md#slugkit/pnpm", &o3, &stub, &|_| {}).unwrap();
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &o3).unwrap();
        assert_eq!((p.tests[0].assertions[0].label, p.planned_runs), (Label::FailingAsIs, 0));

        // No covering test: the add-a-test hint.
        let empty = tempfile::tempdir().unwrap();
        write(&empty.path().join("CLAUDE.md"), CLAUDE_MD);
        let p = plan(&model(empty.path()), empty.path(), "CLAUDE.md#slugkit/pnpm", &o).unwrap();
        assert!(p.tests.is_empty() && p.planned_runs == 0);
        assert!(render_plan_text(&p).contains("no aptitude test covers CLAUDE.md"));
    }

    #[test]
    fn suggested_test_is_a_loadable_skeleton() {
        let dir = repo(None);
        write(
            &dir.path().join("tests/a/t.aptitude.yaml"),
            "name: A\nprompt: p\nfixture: fixture\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nagent_args: [\"--setting-sources\", \"project\"]\nassertions: []\n",
        );
        let mut m = model(dir.path());
        m.items[2].text = "- Pass --at to `remind add`; say \"done for today\".".into();
        let y = suggest_test(&m, dir.path(), "CLAUDE.md#slugkit/filler", &Config::default()).unwrap();
        assert!(y.contains("Save it next to tests/a/t.aptitude.yaml"), "{y}");
        assert!(y.contains("  - { path: \"CLAUDE.md\", from: \"../../CLAUDE.md\" }"), "{y}");
        assert!(y.contains("agent_args: [\"--setting-sources\", \"project\"]"), "{y}");
        assert!(y.contains("  - tool: Bash\n    params: { command: \"--at\" }"), "{y}");
        assert!(y.contains("review: \"TODO: the reply should reflect \\\"done for today\\\"\""), "{y}");

        // It parses as a test file.
        let p = dir.path().join("tests/a/suggested.aptitude.yaml");
        write(&p, &y);
        let (test, o) = crate::yaml::load_test_with_options(&p).unwrap();
        assert_eq!(test.assertions.len(), 4);
        assert_eq!(o.agent_args, ["--setting-sources", "project"]);

        // Without coverage: a TODO context entry copying the file.
        let empty = tempfile::tempdir().unwrap();
        write(&empty.path().join("CLAUDE.md"), CLAUDE_MD);
        let y = suggest_test(&model(empty.path()), empty.path(), "CLAUDE.md#slugkit/filler", &Config::default())
            .unwrap();
        assert!(y.contains("from: \"TODO: relative path to CLAUDE.md\""), "{y}");
        assert!(y.contains("command: \"TODO\""), "{y}");
        // Valid YAML (the TODO `from:` path does not exist yet, so it does not load as a test).
        serde_yaml::from_str::<serde_yaml::Value>(&y).unwrap();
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
            tests: vec![NoChange {
                test: "t".into(),
                assertions: vec![AssertionCounts { assertion: "a".into(), base: c(2, 2), variant: c(2, 2) }],
            }],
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
            persist: true,
            selection: Selection::All,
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
