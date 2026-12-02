//! `aptitude run --without <item>`: does removing one steering item change what the tests
//! measure?
//!
//! For every selected test covering the item's source file, three arms run `runs` times:
//!
//! - **as-is**: the test as written;
//! - **without context**: the test with its `context:` stripped (`--without-context`);
//! - **without the item**: the test with only the item removed.
//!
//! Each assertion gets two labels from the stats vocabulary ([`crate::stats::measured_label`]):
//! *context* compares as-is with without-context, *item* compares as-is with without-the-item.
//! Only an assertion whose context label is `discriminates` can show the item's effect: the
//! item **changed** a test when such an assertion also discriminates without the item, and
//! made **no change** when none does. These are measurements, not verdicts.
//!
//! **Selection.** With no path, every test covering the item's source that has an assertion
//! labeled `discriminates` or `insufficient data` (from the ledger, partial data included) is
//! run. With a path, the tests at that path run. Assertion-term overlap with the item is shown
//! as information only.
//!
//! **Reuse.** Earlier ledger records with the same test path, arm and steering hash count
//! toward `runs` (whichever command made them); only the missing runs execute and are
//! appended. The model is resolved as for a plain run (CLI, then test, then config
//! `defaults:`); when none is set, records of any model are reused and the report says which.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::agents::AgentOptions;
use crate::config::{Config, RunSettings};
use crate::execute::{execute_test_with_options, RunOptions};
use crate::experiment::{coverage, edit};
use crate::ledger::{self, Arm};
use crate::report::TestReport;
use crate::stats::{fisher_p, measured_label, n_phrase, Label, LogEval, StatsConfig, Tally};
use crate::steering::{fnv1a32, Item, Load, SourceKind, SteeringModel, TestRef};
use crate::workspace::Transform;
use crate::yaml::{Assertion, ContextEntry, Test, TestOptions};

pub use crate::ledger::AssertionResult;

/// `source` of the ledger records `run` writes.
pub const SOURCE: &str = "run";

/// Max agent runs in flight at once within one test.
const PARALLEL_RUNS: usize = 2;

// ---------------------------------------------------------------------------
// Running tests
// ---------------------------------------------------------------------------

/// Which arm a run belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    /// The test as-is.
    AsIs,
    /// The test with its `context:` stripped.
    WithoutContext,
    /// The test with the item removed.
    WithoutItem,
}

impl RunKind {
    /// The ledger arm of this kind for item `item_id`.
    pub fn arm(self, item_id: &str) -> Arm {
        match self {
            RunKind::AsIs => Arm::AsIs,
            RunKind::WithoutContext => Arm::WithoutContext,
            RunKind::WithoutItem => Arm::Variant { item_id: item_id.to_string() },
        }
    }

    fn describe(self) -> &'static str {
        match self {
            RunKind::AsIs => "as-is",
            RunKind::WithoutContext => "without context",
            RunKind::WithoutItem => "without the item",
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
    /// Workspace transforms for the without-item arm (empty otherwise).
    pub extra_transforms: &'a [Transform],
    /// The CLI layer of the run settings (`--model`, `--permission-mode`, ...).
    pub cli: &'a RunSettings,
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
        opts.cli = job.cli.clone();
        opts.without_context = job.kind == RunKind::WithoutContext;
        opts.extra_transforms = job.extra_transforms.to_vec();
        execute_test_with_options(job.test, job.test_opts, job.test_path, &opts)
    }
}

// ---------------------------------------------------------------------------
// Run records and the ledger
// ---------------------------------------------------------------------------

/// The part of one run the comparison needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Every assertion passed.
    pub passed: bool,
    pub assertions: Vec<AssertionResult>,
    /// Session tokens (deduplicated by message id), when the log was readable.
    pub tokens: Option<u64>,
    /// Whether an installed skill was invoked (`None`: not recorded or not applicable).
    #[serde(default)]
    pub skill_invoked: Option<bool>,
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
            skill_invoked: None,
        }
    }

    fn from_ledger(r: &ledger::RunRecord) -> Self {
        RunRecord { passed: r.passed, assertions: r.assertions.clone(), tokens: r.tokens, skill_invoked: r.skill_invoked }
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

/// What a test's runs see, for matching ledger records: the resolved settings, the resolved
/// model (`None` = nothing set anywhere), the hashed steering content (the older
/// `steering_hash`, which covers the whole test file) and the [`ledger::Inputs`] parts that
/// do not depend on the model.
#[derive(Debug, Clone)]
pub struct Steering {
    settings: AgentOptions,
    content: Vec<u8>,
    /// `prompt`, `fixture`, `context` of [`ledger::Inputs`].
    parts: [String; 3],
    /// Agent, `git:`, `template:` (hashed into `settings` with the resolved settings).
    extra: String,
}

impl Steering {
    /// The steering of `test` (at `test_path`) run with `settings`.
    pub fn new(test: &Test, test_path: &Path, test_opts: &TestOptions, settings: AgentOptions) -> Self {
        let (fixture, context) = input_parts(test_path, test_opts);
        let extra = format!("agent:{:?} git:{:?} template:{:?}", test.agent, test_opts.git, test_opts.template);
        Steering {
            content: steering_content(test_path, test_opts),
            settings,
            parts: [ledger::content_hash(&["prompt", &test.prompt], &[]), fixture, context],
            extra,
        }
    }

    /// The resolved model.
    pub fn model(&self) -> Option<&str> {
        self.settings.model.as_deref()
    }

    fn settings_for(&self, model: Option<&str>) -> AgentOptions {
        let mut s = self.settings.clone();
        s.model = model.map(str::to_string);
        s
    }

    /// 8 hex chars of [`steering_hash`] for a run with `model`.
    pub fn hash(&self, model: Option<&str>) -> String {
        format!("{:08x}", hash_with(&self.settings_for(model), &self.content))
    }

    /// What a run with `model` sees, in parts.
    pub fn inputs(&self, model: Option<&str>) -> ledger::Inputs {
        let settings = format!("settings:{:?} {}", self.settings_for(model), self.extra);
        ledger::Inputs {
            prompt: self.parts[0].clone(),
            fixture: self.parts[1].clone(),
            context: self.parts[2].clone(),
            settings: ledger::content_hash(&[&settings], &[]),
        }
    }

    /// Whether `r` ran this steering version (`input_hash` for v3 records, `steering_hash`
    /// for older ones), whatever its model.
    pub fn same_version(&self, r: &ledger::RunRecord) -> bool {
        match &r.input_hash {
            Some(i) => *i == self.inputs(r.model.as_deref()).hash(),
            None => r.steering_hash == self.hash(r.model.as_deref()),
        }
    }

    /// Whether ledger record `r` is a run of this steering: same model and hash when a model
    /// is resolved; any model, with the hash that model gives, when none is. A v3 record
    /// matches on `input_hash` (what the agent saw), provided its session log is still
    /// there to evaluate the current assertions on, or its stored results are for the
    /// current test file (same `steering_hash`). Older records match on `steering_hash`.
    fn matches(&self, r: &ledger::RunRecord, memo: &mut HashMap<Option<String>, (String, String)>) -> bool {
        if let Some(m) = self.model() {
            if r.model.as_deref() != Some(m) {
                return false;
            }
        }
        let (h, input) = memo
            .entry(r.model.clone())
            .or_insert_with(|| (self.hash(r.model.as_deref()), self.inputs(r.model.as_deref()).hash()));
        match &r.input_hash {
            Some(i) => i == input && (&r.steering_hash == h || r.session_log.as_deref().is_some_and(Path::is_file)),
            None => &r.steering_hash == h,
        }
    }
}

/// A reused ledger run with the command and model that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reused {
    pub record: RunRecord,
    pub source: String,
    pub model: Option<String>,
    /// The results are the stored ones (no test to evaluate, or the session log is gone);
    /// otherwise the current assertions were evaluated on the session log.
    pub stored: bool,
}

/// The ledger runs available for reuse. `persist: false` (config `ledger: false`) keeps
/// everything in memory: nothing is read or written.
pub struct Store {
    root: PathBuf,
    persist: bool,
    records: Vec<ledger::RunRecord>,
}

impl Store {
    /// Open the ledger under `root`.
    pub fn open(root: &Path, persist: bool) -> Self {
        Store { root: root.to_path_buf(), persist, records: if persist { ledger::read(root) } else { Vec::new() } }
    }

    /// The most recent `n` runs of `arm` of `test_path` with `steering`. With `eval`, a run
    /// whose session log still exists gets the results of the test's current assertions
    /// evaluated on that log; otherwise its stored results.
    pub fn runs(&self, test_path: &Path, arm: &Arm, steering: &Steering, n: usize, eval: Option<&LogEval>) -> Vec<Reused> {
        let mut memo = HashMap::new();
        let matching: Vec<&ledger::RunRecord> = self
            .records
            .iter()
            .filter(|r| r.test_path == test_path && &r.arm == arm)
            .filter(|r| steering.matches(r, &mut memo))
            .collect();
        let skip = matching.len().saturating_sub(n);
        matching[skip..]
            .iter()
            .map(|r| {
                let mut record = RunRecord::from_ledger(r);
                let fresh = eval.zip(r.session_log.as_deref()).and_then(|(e, log)| e.on_log(log, &r.assertions));
                let stored = fresh.is_none();
                if let Some(a) = fresh {
                    record.passed = a.iter().all(|a| a.passed);
                    record.assertions = a;
                }
                Reused { record, source: r.source.clone(), model: r.model.clone(), stored }
            })
            .collect()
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

/// The run settings a test's runs get, resolved exactly as a plain run does: config
/// `defaults:` < the test file < the CLI.
pub fn resolved_settings(config: &Config, test_opts: &TestOptions, cli: &RunSettings) -> AgentOptions {
    RunSettings::resolve(&config.defaults, &test_opts.run_settings(), cli)
}

/// Hash of everything that decides what a test's runs see: the test file itself, the whole
/// fixture tree, the contents of every `context:` source (`from:` files or directories,
/// fixture paths, and `without:` replacements), and the resolved run `settings`. Symlinks
/// are followed, as the workspace copy does; missing paths hash as absent.
pub fn steering_hash(test_path: &Path, test_opts: &TestOptions, settings: &AgentOptions) -> u32 {
    hash_with(settings, &steering_content(test_path, test_opts))
}

fn hash_with(settings: &AgentOptions, content: &[u8]) -> u32 {
    let mut buf = format!("settings:{settings:?}").into_bytes();
    buf.push(0);
    buf.extend_from_slice(content);
    fnv1a32(&buf)
}

/// The file-content part of [`steering_hash`].
fn steering_content(test_path: &Path, test_opts: &TestOptions) -> Vec<u8> {
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    let mut buf: Vec<u8> = Vec::new();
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
    buf
}

/// What a run of `test` with `settings` sees, in parts (the ledger's `inputs`).
pub fn inputs(test: &Test, test_path: &Path, test_opts: &TestOptions, settings: &AgentOptions) -> ledger::Inputs {
    Steering::new(test, test_path, test_opts, settings.clone()).inputs(settings.model.as_deref())
}

/// The `fixture` and `context` parts of [`ledger::Inputs`]: the fixture tree without the
/// paths `context:` puts there (and without the test file), and the `context:` sources
/// (`from:` sources, fixture paths, `without:` replacements).
fn input_parts(test_path: &Path, test_opts: &TestOptions) -> (String, String) {
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    let fixture = test_opts.fixture.as_ref().map(|f| test_dir.join(f));
    let mut context: Vec<u8> = Vec::new();
    let mut add = |label: &str, p: &Path| {
        context.extend_from_slice(label.as_bytes());
        context.push(0);
        hash_path_into(p, &mut context);
    };
    let mut placed: Vec<PathBuf> = Vec::new();
    for entry in &test_opts.context {
        match entry {
            ContextEntry::From { path, from } => {
                add(&format!("from:{}", path.display()), &test_dir.join(from));
                placed.push(path.clone());
            }
            ContextEntry::Path(p) => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", p.display()), &fx.join(p));
                }
                placed.push(p.clone());
            }
            ContextEntry::Replace { path, without } => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", path.display()), &fx.join(path));
                }
                add("without", &test_dir.join(without));
                placed.push(path.clone());
            }
        }
    }
    let mut fx_buf: Vec<u8> = Vec::new();
    if let Some(fx) = &fixture {
        let mut files: Vec<PathBuf> = walkdir::WalkDir::new(fx)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .filter(|f| f.as_path() != test_path)
            .filter(|f| {
                let rel = f.strip_prefix(fx).unwrap_or(f);
                !placed.iter().any(|p| rel.starts_with(p))
            })
            .collect();
        files.sort();
        for f in files {
            fx_buf.extend_from_slice(f.strip_prefix(fx).unwrap_or(&f).to_string_lossy().as_bytes());
            fx_buf.push(0);
            fx_buf.extend_from_slice(&std::fs::read(&f).unwrap_or_default());
            fx_buf.push(0);
        }
    } else {
        fx_buf.extend_from_slice(b"<no fixture>");
    }
    (format!("{:08x}", fnv1a32(&fx_buf)), format!("{:08x}", fnv1a32(&context)))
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
// Comparison (pure)
// ---------------------------------------------------------------------------

/// Passes of assertion `id` over `records` (a run missing it counts as a failure).
pub fn tally(records: &[RunRecord], id: &str) -> Tally {
    Tally { passed: records.iter().filter(|r| r.assertion_passed(id)).count() as u32, runs: records.len() as u32 }
}

/// Whole-test passes over `records`.
pub fn tally_runs(records: &[RunRecord]) -> Tally {
    Tally { passed: records.iter().filter(|r| r.passed).count() as u32, runs: records.len() as u32 }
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

/// One assertion of one test: its pass counts per arm and its two labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionRow {
    pub id: String,
    pub as_is: Tally,
    pub without_context: Tally,
    /// `None` when the without-item arm did not run.
    pub without_item: Option<Tally>,
    /// As-is vs without context ([`measured_label`]).
    pub context: Label,
    /// As-is vs without the item ([`item_label`]: `changed`, `unchanged` or
    /// `insufficient data`), when that arm ran.
    pub item: Option<Label>,
    /// The item's terms this assertion checks (information only; see [`overlap`]).
    pub overlap: Vec<String>,
    /// An `invocation-proxy` ([`crate::stats::invocation_proxies`]): it passes only if the
    /// skill fired.
    #[serde(default)]
    pub proxy: bool,
}

impl AssertionRow {
    /// It discriminates as-is vs without context, so it can show the item's effect.
    pub fn discriminates(&self) -> bool {
        self.context == Label::Discriminates
    }

    /// It discriminates and removing the item changed it.
    pub fn changed(&self) -> bool {
        self.discriminates() && self.item == Some(Label::Changed)
    }

    /// Selectable: discriminates, or not enough data to say.
    fn selectable(&self) -> bool {
        self.discriminates() || self.context == Label::InsufficientData
    }

    /// The context cell: `discriminates`, or `discriminates, invocation-proxy`.
    fn context_cell(&self) -> String {
        if self.proxy {
            format!("{}, {}", self.context, Label::InvocationProxy)
        } else {
            self.context.to_string()
        }
    }

    /// The labels this row shows, for the legend.
    fn labels(&self) -> impl Iterator<Item = Label> {
        [Some(self.context), self.proxy.then_some(Label::InvocationProxy), self.item].into_iter().flatten()
    }
}

/// The item column: as-is vs without the item, in its own vocabulary. A measured gap is
/// `changed`, too few runs (or a single-run gap above `stats.max_p`) is `insufficient data`,
/// anything else `unchanged`. Never `guard`.
pub fn item_label(as_is: Tally, without_item: Tally, cfg: &StatsConfig) -> Label {
    match measured_label(as_is, without_item, cfg) {
        Label::Discriminates => Label::Changed,
        Label::InsufficientData => Label::InsufficientData,
        _ => Label::Unchanged,
    }
}

/// Mark the rows of `test` (repo-relative, under `root`) that are invocation proxies.
fn mark_proxies(root: &Path, test: &Path, rows: &mut [AssertionRow]) {
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let proxies = crate::stats::invocation_proxies(root, test, &ids);
    for r in rows {
        r.proxy = proxies.iter().any(|p| id_matches(p, &r.id));
    }
}

/// Per-assertion rows from each arm's runs (`variant` is `None` when not run).
pub fn rows(
    as_is: &[RunRecord],
    without: &[RunRecord],
    variant: Option<&[RunRecord]>,
    overlap_of: &dyn Fn(&str) -> Vec<String>,
    cfg: &StatsConfig,
) -> Vec<AssertionRow> {
    let mut arms: Vec<&[RunRecord]> = vec![as_is, without];
    arms.extend(variant);
    ids_of(&arms)
        .into_iter()
        .map(|id| {
            let a = tally(as_is, &id);
            let w = tally(without, &id);
            let v = variant.map(|v| tally(v, &id));
            AssertionRow {
                context: measured_label(a, w, cfg),
                item: v.map(|v| item_label(a, v, cfg)),
                overlap: overlap_of(&id),
                proxy: false,
                as_is: a,
                without_context: w,
                without_item: v,
                id,
            }
        })
        .collect()
}

/// `a: guard; b: no gap`.
fn labels_phrase(rows: &[AssertionRow]) -> String {
    rows.iter().map(|r| format!("{}: {}", r.id, r.context_cell())).collect::<Vec<_>>().join("; ")
}

/// How one test came out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TestStatus {
    /// A discriminating assertion also discriminates without the item.
    Changed,
    /// No discriminating assertion changed without the item.
    NoChange,
    /// The test cannot show the item's effect.
    NotMeasured { reason: String },
}

/// The per-test result of a [`VariantReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestOutcome {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    #[serde(flatten)]
    pub status: TestStatus,
    /// Whole-test passes per arm.
    pub as_is: Tally,
    pub without_context: Tally,
    pub without_item: Option<Tally>,
    pub assertions: Vec<AssertionRow>,
}

impl TestOutcome {
    fn not_measured(t: &TestRef, reason: String) -> Self {
        TestOutcome {
            test: t.test_path.clone(),
            name: t.name.clone(),
            status: TestStatus::NotMeasured { reason },
            as_is: Tally::default(),
            without_context: Tally::default(),
            without_item: None,
            assertions: Vec::new(),
        }
    }
}

/// Judge one test from its runs (`variant` is `None` when the without-item arm did not run).
pub fn judge(
    test: &TestRef,
    as_is: &[RunRecord],
    without: &[RunRecord],
    variant: Option<&[RunRecord]>,
    overlap_of: &dyn Fn(&str) -> Vec<String>,
    cfg: &StatsConfig,
) -> TestOutcome {
    let rows = rows(as_is, without, variant, overlap_of, cfg);
    let status = if rows.is_empty() {
        TestStatus::NotMeasured { reason: "the test reported no assertions".into() }
    } else if !rows.iter().any(AssertionRow::discriminates) {
        TestStatus::NotMeasured { reason: format!("no assertion discriminates ({})", labels_phrase(&rows)) }
    } else if variant.is_none() {
        TestStatus::NotMeasured { reason: "the without-item arm did not run".into() }
    } else if rows.iter().any(AssertionRow::changed) {
        TestStatus::Changed
    } else {
        TestStatus::NoChange
    };
    TestOutcome {
        test: test.test_path.clone(),
        name: test.name.clone(),
        status,
        as_is: tally_runs(as_is),
        without_context: tally_runs(without),
        without_item: variant.map(tally_runs),
        assertions: rows,
    }
}

/// Pass counts of one discriminating assertion, as-is and without the item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionCounts {
    pub assertion: String,
    pub as_is: Tally,
    pub without_item: Tally,
    /// Two-sided Fisher exact p of as-is vs without the item.
    pub p: f64,
}

impl AssertionCounts {
    pub fn new(assertion: &str, as_is: Tally, without_item: Tally) -> Self {
        AssertionCounts { assertion: assertion.into(), as_is, without_item, p: fisher_p(as_is, without_item) }
    }
}

/// A test whose discriminating assertions did not change, with their counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoChange {
    pub test: PathBuf,
    pub assertions: Vec<AssertionCounts>,
    /// Every discriminating assertion is an invocation proxy: the skill still fired, which
    /// says little about the item.
    #[serde(default)]
    pub proxy_only: bool,
}

/// What a no-change verdict adds when every discriminating assertion is an invocation proxy.
pub const PROXY_ONLY: &str = "the skill still fired; this says little about the item";

/// What removing the item did, over all tests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Verdict {
    /// A discriminating assertion discriminates without the item too.
    Changed { test: PathBuf, assertions: Vec<AssertionCounts> },
    /// At least one test measured it, and no discriminating assertion changed.
    NoChange { tests: Vec<NoChange> },
    /// No test could measure it.
    NotMeasured { reason: String },
}

/// `(a, b): as-is 2/2, without the item 2/2, p=1.00`, or per assertion when the counts
/// differ.
fn counts_phrase(a: &[AssertionCounts]) -> String {
    let ids: Vec<&str> = a.iter().map(|c| c.assertion.as_str()).collect();
    match a.first() {
        Some(f) if a.iter().all(|c| c.as_is == f.as_is && c.without_item == f.without_item) => {
            format!("({}): as-is {}, without the item {}, p={:.2}", ids.join(", "), f.as_is, f.without_item, f.p)
        }
        _ => {
            let per: Vec<String> = a
                .iter()
                .map(|c| format!("{}: as-is {}, without the item {}, p={:.2}", c.assertion, c.as_is, c.without_item, c.p))
                .collect();
            format!("({})", per.join("; "))
        }
    }
}

/// `; n=3/arm, low n` over the as-is and without-item runs of `counts` (smallest arms).
fn counts_n<'a>(counts: impl IntoIterator<Item = &'a AssertionCounts>) -> String {
    let (mut a, mut v) = (u32::MAX, u32::MAX);
    for c in counts {
        a = a.min(c.as_is.runs);
        v = v.min(c.without_item.runs);
    }
    if a == u32::MAX {
        return String::new();
    }
    format!("; {}", n_phrase(a, v))
}

fn no_change_phrase(t: &NoChange) -> String {
    let mut s = counts_phrase(&t.assertions);
    if t.proxy_only {
        s.push_str(&format!(" ({PROXY_ONLY})"));
    }
    s
}

impl Verdict {
    /// One-line summary of the measurement.
    pub fn summary(&self) -> String {
        match self {
            Verdict::Changed { test, assertions } => {
                let r: Vec<String> = assertions
                    .iter()
                    .map(|r| format!("\"{}\" ({} -> {}, p={:.2})", r.assertion, r.as_is, r.without_item, r.p))
                    .collect();
                format!("changed: without the item, {} in {}{}", r.join(", "), test.display(), counts_n(assertions))
            }
            Verdict::NoChange { tests } => {
                let n = counts_n(tests.iter().flat_map(|t| &t.assertions));
                match tests.as_slice() {
                    [t] => format!("no change in discriminating assertions {}{n}", no_change_phrase(t)),
                    _ => {
                        let per: Vec<String> =
                            tests.iter().map(|t| format!("{} {}", t.test.display(), no_change_phrase(t))).collect();
                        format!("no change in discriminating assertions of {} tests: {}{n}", tests.len(), per.join("; "))
                    }
                }
            }
            Verdict::NotMeasured { reason } => format!("not measured: {reason}"),
        }
    }
}

/// Combine per-test outcomes.
pub fn decide(outcomes: &[TestOutcome]) -> Verdict {
    if outcomes.is_empty() {
        return Verdict::NotMeasured { reason: "no aptitude test covers this item".into() };
    }
    let counts = |o: &TestOutcome, pred: fn(&AssertionRow) -> bool| -> Vec<AssertionCounts> {
        o.assertions
            .iter()
            .filter(|a| pred(a))
            .filter_map(|a| Some(AssertionCounts::new(&a.id, a.as_is, a.without_item?)))
            .collect()
    };
    if let Some(o) = outcomes.iter().find(|o| o.status == TestStatus::Changed) {
        return Verdict::Changed { test: o.test.clone(), assertions: counts(o, AssertionRow::changed) };
    }
    let measured: Vec<NoChange> = outcomes
        .iter()
        .filter(|o| o.status == TestStatus::NoChange)
        .map(|o| NoChange {
            test: o.test.clone(),
            assertions: counts(o, AssertionRow::discriminates),
            proxy_only: o.assertions.iter().filter(|a| a.discriminates()).all(|a| a.proxy),
        })
        .collect();
    if !measured.is_empty() {
        return Verdict::NoChange { tests: measured };
    }
    let reasons: Vec<String> = outcomes
        .iter()
        .map(|o| match &o.status {
            TestStatus::NotMeasured { reason } => format!("{}: {reason}", o.test.display()),
            _ => o.test.display().to_string(),
        })
        .collect();
    Verdict::NotMeasured { reason: reasons.join("; ") }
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
        bail!("{} is not a steering source in the model{}", rel.display(), list_sources(model));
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
        s.push_str(&format!("\n  {}:{}  {}  {}", i.source.display(), i.lines.0, first_line(&i.text), i.id));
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

/// Which tests run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Selection {
    /// Tests covering the item's source with an assertion that discriminates or lacks data.
    #[default]
    Covering,
    /// These tests (repo-relative): the path given to `run`.
    Tests(Vec<PathBuf>),
}

impl Selection {
    fn name(&self) -> &'static str {
        match self {
            Selection::Covering => "covering",
            Selection::Tests(_) => "path",
        }
    }
}

/// Settings of one `run --without`.
#[derive(Debug, Clone)]
pub struct VariantOptions {
    /// Runs per arm.
    pub runs: u32,
    /// The CLI layer of the run settings.
    pub cli: RunSettings,
    /// Runner config: test discovery and `defaults:`.
    pub config: Config,
    /// `stats:` (label thresholds).
    pub stats: StatsConfig,
    /// Read and append the run ledger. `false` keeps results in memory only.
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

/// Tokens the item costs.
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
    /// Runs reused from the ledger.
    pub reused_runs: u32,
    /// Reused runs by the command that made them.
    pub reused_by_source: BTreeMap<String, u32>,
    /// Reused runs by model (`default` = none set).
    pub reused_by_model: BTreeMap<String, u32>,
    /// Session tokens of the new runs (only those whose log was readable).
    pub tokens_used: u64,
    /// Of `reused_runs`, those whose stored results were used (session log gone); the
    /// others had the current assertions evaluated on their session logs.
    #[serde(default)]
    pub reused_stored: u32,
}

impl RunStats {
    fn reuse<'a>(&mut self, runs: impl IntoIterator<Item = &'a Reused>) {
        for r in runs {
            self.reused_runs += 1;
            self.reused_stored += r.stored as u32;
            *self.reused_by_source.entry(r.source.clone()).or_default() += 1;
            *self.reused_by_model.entry(r.model.clone().unwrap_or_else(|| "default".into())).or_default() += 1;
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

/// The result of `aptitude run --without <item>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariantReport {
    pub target: Target,
    #[serde(flatten)]
    pub verdict: Verdict,
    /// Runs per arm.
    pub runs: u32,
    /// `runs` is below [`crate::stats::LOW_N`].
    pub low_n: bool,
    /// `covering` (no path) or `path`.
    pub selection: String,
    pub tests: Vec<TestOutcome>,
    /// Covering tests not run (no path only).
    pub skipped: Vec<SkippedTest>,
    pub savings: Savings,
    pub stats: RunStats,
    /// Label thresholds used.
    pub stats_config: StatsConfig,
    /// Tests that could not be loaded during coverage.
    pub warnings: Vec<String>,
    /// The distinctive terms the item names (code spans, flags, commands, paths, quoted
    /// strings), lowercased; see [`item_terms`].
    pub item_terms: Vec<String>,
    /// The subset of `item_terms` the considered tests' assertions mention (information).
    pub assertion_overlap: Vec<String>,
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
        AssertionTerms { per: test.assertions.iter().map(|a| (a.id.clone(), overlap(terms, &assertion_texts_of(a)))).collect() }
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

    /// Rows for assertions no run has reported yet (`insufficient data`).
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
                as_is: Tally::default(),
                without_context: Tally::default(),
                without_item: None,
                context: Label::InsufficientData,
                item: None,
                overlap: o.clone(),
                proxy: false,
            })
            .collect()
    }
}

/// Whether run id `run_id` was reported by the assertion with `id:` `yaml_id` (itself, or a
/// sub-assertion `<id>.<suffix>`).
fn id_matches(yaml_id: &str, run_id: &str) -> bool {
    run_id == yaml_id || run_id.strip_prefix(yaml_id).is_some_and(|r| r.starts_with('.'))
}

/// Everything a test needs before its runs.
struct TestSetup {
    tref: TestRef,
    test: Test,
    test_opts: TestOptions,
    test_path: PathBuf,
    variant_transforms: Vec<Transform>,
    steering: Steering,
    item_id: String,
    terms: AssertionTerms,
    /// The repo root (for [`mark_proxies`]).
    root: PathBuf,
    /// The current assertions, evaluated on reused runs' session logs.
    eval: Option<LogEval>,
}

impl TestSetup {
    /// `Some(N)` when every one of the N as-is runs of this steering that recorded it shows
    /// no installed skill invoked (N > 0).
    fn never_invoked(&self, store: &Store) -> Option<usize> {
        let runs = store.runs(&self.tref.test_path, &Arm::AsIs, &self.steering, usize::MAX, None);
        let known: Vec<bool> = runs.iter().filter_map(|r| r.record.skill_invoked).collect();
        (!known.is_empty() && known.iter().all(|i| !i)).then_some(known.len())
    }

    /// Why covering selection skips this test before looking at labels.
    fn skip_reason(&self, store: &Store) -> Option<String> {
        self.never_invoked(store).map(|n| format!("skill never invoked in {n} as-is run{}", if n == 1 { "" } else { "s" }))
    }

    /// Reusable runs of each arm (at most `n`).
    fn reusable(&self, store: &Store, n: usize) -> [Vec<Reused>; 3] {
        let arm = |k: RunKind| store.runs(&self.tref.test_path, &k.arm(&self.item_id), &self.steering, n, self.eval.as_ref());
        [arm(RunKind::AsIs), arm(RunKind::WithoutContext), arm(RunKind::WithoutItem)]
    }

    /// Per-assertion rows from whatever runs there are (partial arms included), plus
    /// `insufficient data` rows for assertions no run has reported.
    fn prior_rows(&self, have: &[Vec<Reused>; 3], cfg: &StatsConfig) -> Vec<AssertionRow> {
        let recs = |v: &Vec<Reused>| v.iter().map(|r| r.record.clone()).collect::<Vec<_>>();
        let variant = (!have[2].is_empty()).then(|| recs(&have[2]));
        let mut rows = rows(&recs(&have[0]), &recs(&have[1]), variant.as_deref(), &|id| self.terms.of(id), cfg);
        rows.extend(self.terms.unmeasured(&rows));
        mark_proxies(&self.root, &self.tref.test_path, &mut rows);
        rows
    }
}

/// Why `rows` do not select their test, or `None` when one discriminates or lacks data (or
/// nothing is known yet).
fn not_selected(rows: &[AssertionRow]) -> Option<String> {
    if rows.is_empty() || rows.iter().any(AssertionRow::selectable) {
        return None;
    }
    Some(format!("no assertion discriminates ({})", labels_phrase(rows)))
}

/// The tests considered: the named ones, or those covering the item's source.
fn candidates(root: &Path, opts: &VariantOptions, covering: &[TestRef]) -> Result<Vec<TestRef>> {
    match &opts.selection {
        Selection::Tests(paths) => paths
            .iter()
            .map(|p| {
                let test =
                    crate::yaml::load_test(&root.join(p)).with_context(|| format!("Failed to load test {}", p.display()))?;
                Ok(TestRef { test_path: p.clone(), name: test.name })
            })
            .collect(),
        Selection::Covering => Ok(covering.to_vec()),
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

fn target_of(item: &Item) -> Target {
    Target { id: item.id.clone(), source: item.source.clone(), lines: item.lines, text: item.text.clone() }
}

/// Run the three arms for item `item_id` of `model` (built from the repo at `root`).
/// `progress` receives one line per step.
pub fn measure(
    model: &SteeringModel,
    root: &Path,
    item_id: &str,
    opts: &VariantOptions,
    runner: &dyn Runner,
    progress: &dyn Fn(&str),
) -> Result<VariantReport> {
    if opts.runs == 0 {
        bail!("--runs must be at least 1");
    }
    let root = root.canonicalize().with_context(|| format!("Repo root not found: {}", root.display()))?;
    let item = model.item(item_id).with_context(|| format!("no item with id `{item_id}`"))?;
    let (cov, warnings) = coverage::build(&root, &opts.config, model)?;
    let n = opts.runs as usize;

    let mut report = VariantReport {
        target: target_of(item),
        verdict: Verdict::NotMeasured { reason: format!("no aptitude test covers {}", item.source.display()) },
        runs: opts.runs,
        low_n: opts.runs < crate::stats::LOW_N,
        selection: opts.selection.name().into(),
        tests: Vec::new(),
        skipped: Vec::new(),
        savings: savings(model, item),
        stats: RunStats::default(),
        stats_config: opts.stats,
        warnings,
        item_terms: item_terms(item),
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
            Err(reason) => report.tests.push(TestOutcome::not_measured(t, reason)),
        }
    }
    report.assertion_overlap = union_overlap(&setups, &report.item_terms);

    let mut selected = Vec::new();
    for s in setups {
        if opts.selection == Selection::Covering {
            let reason =
                s.skip_reason(&store).or_else(|| not_selected(&s.prior_rows(&s.reusable(&store, n), &opts.stats)));
            if let Some(reason) = reason {
                report.skipped.push(SkippedTest { test: s.tref.test_path.clone(), name: s.tref.name.clone(), reason });
                continue;
            }
        }
        selected.push(s);
    }
    if selected.is_empty() && !report.skipped.is_empty() {
        report.verdict = Verdict::NotMeasured {
            reason: "every covering test was skipped (see \"not run\"); nothing was run \
                     (pass a test path to run it anyway)"
                .into(),
        };
        return Ok(report);
    }

    for s in &selected {
        let outcome = run_test(s, opts, runner, &mut store, &mut report.stats, progress)?;
        report.tests.push(outcome);
    }
    report.verdict = decide(&report.tests);
    Ok(report)
}

/// Load test `t` and work out its runs for `item`; `Err(reason)` when the test cannot show
/// the item's effect whatever its runs show.
fn setup_test(
    model: &SteeringModel,
    root: &Path,
    item: &Item,
    t: &TestRef,
    item_terms: &[String],
    opts: &VariantOptions,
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
    let variant_transforms = edit::removal_transforms(model, root, &item.id, &ws_rel)?;
    let settings = resolved_settings(&opts.config, &test_opts, &opts.cli);
    let steering = Steering::new(&test, &test_path, &test_opts, settings);
    let terms = AssertionTerms::new(&test, item_terms);
    let eval = LogEval::load(&test_path);
    Ok(Ok(TestSetup {
        tref: t.clone(),
        test,
        test_opts,
        test_path,
        variant_transforms,
        steering,
        item_id: item.id.clone(),
        terms,
        root: root.to_path_buf(),
        eval,
    }))
}

fn run_test(
    setup: &TestSetup,
    opts: &VariantOptions,
    runner: &dyn Runner,
    store: &mut Store,
    stats: &mut RunStats,
    progress: &dyn Fn(&str),
) -> Result<TestOutcome> {
    let mut arm = |kind: RunKind| -> Result<Vec<RunRecord>> {
        let transforms: &[Transform] = if kind == RunKind::WithoutItem { &setup.variant_transforms } else { &[] };
        let job = RunJob {
            test: &setup.test,
            test_opts: &setup.test_opts,
            test_path: &setup.test_path,
            kind,
            extra_transforms: transforms,
            cli: &opts.cli,
        };
        ensure_runs(store, setup, kind, opts.runs, runner, &job, stats, progress)
    };
    let ov = |id: &str| setup.terms.of(id);
    let as_is = arm(RunKind::AsIs)?;
    let without = arm(RunKind::WithoutContext)?;
    let mut outcome = if !rows(&as_is, &without, None, &ov, &opts.stats).iter().any(AssertionRow::discriminates) {
        judge(&setup.tref, &as_is, &without, None, &ov, &opts.stats)
    } else {
        let variant = arm(RunKind::WithoutItem)?;
        judge(&setup.tref, &as_is, &without, Some(&variant), &ov, &opts.stats)
    };
    mark_proxies(&setup.root, &setup.tref.test_path, &mut outcome.assertions);
    Ok(outcome)
}

/// Make sure `n` runs of `kind` exist: reuse what the ledger has (partial included) and run
/// only the missing ones (up to [`PARALLEL_RUNS`] at a time), appending each to the ledger.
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
    let t = &setup.tref;
    let arm = kind.arm(&setup.item_id);
    let have = store.runs(&t.test_path, &arm, &setup.steering, n, setup.eval.as_ref());
    stats.reuse(&have);
    let skills = context_skills(&setup.test_opts);
    let model = setup.steering.model().map(str::to_string);
    let hash = setup.steering.hash(model.as_deref());
    let inputs = setup.steering.inputs(model.as_deref());
    let mut done = have.len();
    while done < n {
        let batch = (n - done).min(PARALLEL_RUNS);
        progress(&format!("{}: {}, runs {}-{} of {n}", t.test_path.display(), kind.describe(), done + 1, done + batch));
        let results: Vec<Result<TestReport>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..batch).map(|_| s.spawn(|| runner.run(job))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("agent run panicked")))).collect()
        });
        let mut first_err = None;
        for r in results {
            match r {
                Ok(report) => {
                    let rec = RunRecord::from_report(&report);
                    let invoked = read_log(&report).map(|l| skills_in_log(&l)).unwrap_or_default();
                    let skill_invoked = (!skills.is_empty())
                        .then(|| invoked.iter().any(|i| skills.iter().any(|s| crate::trigger::skill_matches(i, s))));
                    stats.new_runs += 1;
                    stats.tokens_used += rec.tokens.unwrap_or(0);
                    store.add(ledger::RunRecord {
                        v: ledger::VERSION,
                        ts: now(),
                        source: SOURCE.into(),
                        test_path: t.test_path.clone(),
                        test_name: t.name.clone(),
                        arm: arm.clone(),
                        steering_hash: hash.clone(),
                        model: model.clone(),
                        session_log: report.session_log_path.clone(),
                        passed: rec.passed,
                        assertions: rec.assertions,
                        skill_invoked,
                        skills_invoked: invoked,
                        tokens: rec.tokens,
                        usage: report.usage,
                        input_hash: Some(inputs.hash()),
                        inputs: Some(inputs.clone()),
                        facts: report.session_log_path.as_deref().and_then(ledger::RunFacts::from_session),
                        truncated: false,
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
    Ok(store.runs(&t.test_path, &arm, &setup.steering, n, setup.eval.as_ref()).into_iter().map(|r| r.record).collect())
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

fn fmt_opt(t: &Option<Tally>) -> String {
    t.map(|t| t.to_string()).unwrap_or_else(|| "-".into())
}

/// Width of the context column for `rows`.
fn context_width<'a>(rows: impl IntoIterator<Item = &'a AssertionRow>) -> usize {
    rows.into_iter().map(|r| r.context_cell().len()).max().unwrap_or(0).max(17)
}

/// The test row, then one row per assertion: counts per arm and both labels.
fn render_rows(s: &mut String, test: &Path, counts: [String; 3], state: &str, rows: &[AssertionRow], cw: usize) {
    s.push_str(&format!("  {:<44}  {:>5}  {:>7}  {:>8}  {state}\n", test.display(), counts[0], counts[1], counts[2]));
    for r in rows {
        let over = if r.overlap.is_empty() { String::new() } else { format!("  checks {}", fmt_terms(&r.overlap)) };
        s.push_str(&format!(
            "      {:<40}  {:>5}  {:>7}  {:>8}  {:<cw$}  {}{over}\n",
            r.id,
            r.as_is.to_string(),
            r.without_context.to_string(),
            fmt_opt(&r.without_item),
            r.context_cell(),
            r.item.map(Label::name).unwrap_or("-"),
        ));
    }
}

fn table_head(cw: usize) -> String {
    format!("\n  {:<44}  as-is  w/o ctx  w/o item  {:<cw$}  item\n", "test / assertion", "context")
}

/// The legend of the labels `rows` show, and the thresholds behind them.
fn render_legend<'a>(rows: impl IntoIterator<Item = &'a AssertionRow>, cfg: &StatsConfig) -> String {
    let mut s = String::from("\n");
    s.push_str(&crate::stats::legend(rows.into_iter().flat_map(AssertionRow::labels)));
    s.push_str(&format!(
        "  (context: as-is vs without context; item: as-is vs without the item; min_gap {}, min_runs {}, max_p {})\n",
        cfg.min_gap, cfg.min_runs, cfg.max_p
    ));
    s
}

fn render_reuse(stats: &RunStats) -> String {
    if stats.reused_by_source.is_empty() {
        return format!("{} reused", stats.reused_runs);
    }
    let per: Vec<String> = stats.reused_by_source.iter().map(|(k, v)| format!("{v} from {k}")).collect();
    let models: Vec<String> = stats.reused_by_model.iter().map(|(k, v)| format!("{k} {v}")).collect();
    format!(
        "{} reused from the ledger ({}; models: {}; {})",
        stats.reused_runs,
        per.join(", "),
        models.join(", "),
        reuse_basis(stats.reused_runs, stats.reused_stored)
    )
}

/// `re-evaluated on logs`, `2 stored (logs gone)`, or both: how reused runs got their
/// results.
pub fn reuse_basis(reused: u32, stored: u32) -> String {
    match (reused - stored.min(reused), stored) {
        (_, 0) => "re-evaluated on logs".into(),
        (0, s) => format!("{s} stored (logs gone)"),
        (_, s) => format!("re-evaluated on logs, {s} stored (logs gone)"),
    }
}

fn loc_of(t: &Target) -> String {
    let (a, b) = t.lines;
    if a == b {
        format!("{}:{a}", t.source.display())
    } else {
        format!("{}:{a}-{b}", t.source.display())
    }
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

fn savings_line(s: &Savings) -> String {
    let per = match s.per {
        SavingsUnit::Session => "session",
        SavingsUnit::Invocation => "invocation",
        SavingsUnit::Load => "load",
    };
    format!("the item costs {} tokens/{per}", s.tokens)
}

/// Text rendering of a report.
pub fn render_text(r: &VariantReport) -> String {
    let mut s = String::new();
    s.push_str(&format!("{}  {}\n", loc_of(&r.target), first_line(&r.target.text)));
    s.push_str(&format!("  {}\n", r.verdict.summary()));
    if !r.tests.is_empty() || !r.skipped.is_empty() {
        s.push_str(&format!("  {}\n", overlap_line(&r.item_terms, &r.assertion_overlap)));
    }
    s.push_str(&format!("  {}\n", savings_line(&r.savings)));
    if !r.tests.is_empty() {
        let cw = context_width(r.tests.iter().flat_map(|t| &t.assertions));
        s.push_str(&table_head(cw));
        for t in &r.tests {
            let n = || n_phrase(t.as_is.runs, t.without_item.map(|v| v.runs).unwrap_or(0));
            let proxy_only = {
                let mut d = t.assertions.iter().filter(|a| a.discriminates()).peekable();
                d.peek().is_some() && d.all(|a| a.proxy)
            };
            let state = match &t.status {
                TestStatus::Changed => format!("changed ({})", n()),
                TestStatus::NoChange if proxy_only => format!("no change ({}; {PROXY_ONLY})", n()),
                TestStatus::NoChange => format!("no change ({})", n()),
                TestStatus::NotMeasured { reason } => format!("not measured: {reason}"),
            };
            let counts = [t.as_is.to_string(), t.without_context.to_string(), fmt_opt(&t.without_item)];
            render_rows(&mut s, &t.test, counts, &state, &t.assertions, cw);
        }
        s.push_str(&render_legend(r.tests.iter().flat_map(|t| &t.assertions), &r.stats_config));
    }
    if !r.skipped.is_empty() {
        s.push_str("\n  not run:\n");
        for k in &r.skipped {
            s.push_str(&format!("    {}: {}\n", k.test.display(), k.reason));
        }
    }
    if matches!(r.verdict, Verdict::NotMeasured { .. }) && r.tests.is_empty() && r.skipped.is_empty() {
        s.push_str(&add_test_hint(&r.target.source));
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
        "\n  To measure it, add a test whose `context:` copies {src} into its workspace, e.g.\n  tests/<name>/test.aptitude.yaml:\n\n    name: \"<behavior the rule asks for>\"\n    prompt: \"<a task where the rule matters>\"\n    fixture: ./fixture\n    context:\n      - {{ path: {ws}, from: <relative path to {src}> }}\n    assertions:\n      - tool: Bash\n        params: {{ command: \"<what the rule requires>\" }}\n\n  An assertion discriminates when it passes as-is and fails with `aptitude run --without-context`.\n"
    )
}

// ---------------------------------------------------------------------------
// Assertion overlap (information only)
// ---------------------------------------------------------------------------

/// Words too common to tell what an item teaches.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "any", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from",
    "has", "have", "if", "in", "into", "is", "it", "its", "no", "not", "of", "on", "or", "so",
    "that", "the", "their", "then", "there", "these", "this", "to", "use", "was", "we", "when",
    "with", "you", "your", "true", "false", "null", "none", "todo", "e.g", "i.e", "etc",
];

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

/// The distinctive terms of `item`, in order of appearance: words of code spans and fenced
/// code, flags anywhere in the text, the item's command / script / path references, and
/// quoted strings. Plain prose words are not terms.
pub fn item_terms(item: &Item) -> Vec<String> {
    use crate::steering::RefKind;
    let mut out: Vec<String> = Vec::new();
    let mut add = |t: String| {
        if !out.contains(&t) {
            out.push(t);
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
            tokens(&placeholder.replace_all(line, " ")).into_iter().for_each(&mut add);
        } else {
            prose.push_str(line);
            prose.push('\n');
        }
    }
    let span = regex::Regex::new(r"`([^`\n]+)`").expect("valid regex");
    for c in span.captures_iter(&prose) {
        tokens(&placeholder.replace_all(&c[1], " ")).into_iter().for_each(&mut add);
    }
    let flag = regex::Regex::new(r"(?:^|[\s(\[,])(--?[A-Za-z][A-Za-z0-9-]*)").expect("valid regex");
    for c in flag.captures_iter(&prose) {
        add(c[1].to_lowercase());
    }
    for r in &item.refs {
        if r.kind == RefKind::Url {
            continue;
        }
        let v = r.value.trim().trim_matches('/').to_lowercase();
        if tokens(&v).is_empty() {
            continue;
        }
        if v.contains(char::is_whitespace) {
            tokens(&v).into_iter().for_each(&mut add);
        } else {
            // Keep a path whole: overlap also matches its file name.
            add(v);
        }
    }
    // A quote may wrap onto the next line: match on the prose with line breaks as spaces.
    let one_line = prose.replace('\n', " ");
    let quoted = regex::Regex::new(r#""([^"]{2,80})"|“([^”]{2,80})”"#).expect("valid regex");
    for c in quoted.captures_iter(&one_line) {
        let q = c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()).unwrap_or("");
        let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
        let toks = tokens(&q);
        match toks.len() {
            0 => {}
            1 => add(toks[0].clone()),
            _ => add(q.trim().to_lowercase()),
        }
    }
    out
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
    out.extend([&a.file_changed, &a.file_unchanged, &a.file_read, &a.file_not_read, &a.in_agent].into_iter().flatten().cloned());
    if let Some(fc) = &a.file_contains {
        out.push(fc.path.clone());
        out.push(fc.pattern.clone());
    }
    out
}

/// The terms of `terms` that `texts` (assertion strings) mention. A single-word term matches
/// an assertion token (regex escapes like `\.` are undone first, and path tokens also count
/// by each segment); a path also matches by its file name; a phrase or path matches as a
/// substring, and a phrase also by any of its words of 6+ letters.
pub fn overlap(terms: &[String], texts: &[String]) -> Vec<String> {
    // Regex class escapes (`\b`, `\s`, ...) separate words; escaped punctuation is literal.
    let class = regex::Regex::new(r"\\[bBsSdDwWAzZ]").expect("valid regex");
    let lowered: Vec<String> = texts
        .iter()
        .map(|t| class.replace_all(t, " ").replace("\\.", ".").replace("\\-", "-").replace("\\/", "/").to_lowercase())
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
                        && tokens(term)
                            .iter()
                            .any(|w| w.chars().filter(char::is_ascii_alphabetic).count() >= 6 && vocab.contains(w)))
            } else {
                vocab.contains(term.as_str())
            }
        })
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// The plan (`run --without ... --list-tests`)
// ---------------------------------------------------------------------------

/// One considered test in a [`VariantPlan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedTest {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    /// Why the test cannot show the item's effect, known before any runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_measurable: Option<String>,
    /// Why selection leaves the test out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_selected: Option<String>,
    /// Reusable runs per arm (at most `runs`).
    pub as_is: Tally,
    pub without_context: Tally,
    pub without_item: Tally,
    /// Per-assertion labels from the reusable runs.
    pub assertions: Vec<AssertionRow>,
    /// Most new runs this test needs (fewer if no assertion turns out to discriminate).
    pub planned_runs: u32,
    /// Of the reusable runs, those with stored results only (session log gone); the others
    /// are re-evaluated on their logs.
    #[serde(default)]
    pub reused_stored: u32,
}

/// What `run --without <item> --list-tests` prints: tests, cached runs and planned runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariantPlan {
    pub target: Target,
    /// Runs per arm.
    pub runs: u32,
    /// `covering` or `path`.
    pub selection: String,
    pub tests: Vec<PlannedTest>,
    pub item_terms: Vec<String>,
    pub assertion_overlap: Vec<String>,
    /// Most new agent runs a real run would start.
    pub planned_runs: u32,
    pub reused: RunStats,
    pub warnings: Vec<String>,
    /// Label thresholds used.
    pub stats_config: StatsConfig,
}

/// Plan the runs for `item_id` without running anything or writing the ledger.
pub fn plan(model: &SteeringModel, root: &Path, item_id: &str, opts: &VariantOptions) -> Result<VariantPlan> {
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

    let mut planned = Vec::new();
    let mut setups = Vec::new();
    let mut reused = RunStats::default();
    for t in &tests {
        let mut p = PlannedTest {
            test: t.test_path.clone(),
            name: t.name.clone(),
            not_measurable: None,
            not_selected: None,
            as_is: Tally::default(),
            without_context: Tally::default(),
            without_item: Tally::default(),
            assertions: Vec::new(),
            planned_runs: 0,
            reused_stored: 0,
        };
        let setup = match setup_test(model, &root, item, t, &item_terms, opts) {
            Ok(Ok(s)) => s,
            Ok(Err(reason)) => {
                p.not_measurable = Some(reason);
                planned.push(p);
                continue;
            }
            Err(e) => {
                p.not_measurable = Some(format!("{e:#}"));
                planned.push(p);
                continue;
            }
        };
        let have = setup.reusable(&store, n);
        let whole = |v: &Vec<Reused>| tally_runs(&v.iter().map(|r| r.record.clone()).collect::<Vec<_>>());
        (p.as_is, p.without_context, p.without_item) = (whole(&have[0]), whole(&have[1]), whole(&have[2]));
        p.assertions = setup.prior_rows(&have, &opts.stats);
        p.reused_stored = have.iter().flatten().filter(|r| r.stored).count() as u32;
        if opts.selection == Selection::Covering {
            p.not_selected = setup.skip_reason(&store).or_else(|| not_selected(&p.assertions));
        }
        if p.not_selected.is_none() {
            let missing = |i: usize| (n - have[i].len()) as u32;
            let first = missing(0) + missing(1);
            p.planned_runs = if first == 0 && !p.assertions.iter().any(AssertionRow::discriminates) {
                0
            } else {
                first + missing(2)
            };
            reused.reuse(have.iter().flatten());
        }
        planned.push(p);
        setups.push(setup);
    }
    Ok(VariantPlan {
        target: target_of(item),
        runs: opts.runs,
        selection: opts.selection.name().into(),
        planned_runs: planned.iter().map(|p| p.planned_runs).sum(),
        reused,
        tests: planned,
        assertion_overlap: union_overlap(&setups, &item_terms),
        item_terms,
        warnings,
        stats_config: opts.stats,
    })
}

/// Text rendering of a [`VariantPlan`].
pub fn render_plan_text(p: &VariantPlan) -> String {
    let mut s = String::new();
    s.push_str(&format!("{}  {}\n", loc_of(&p.target), first_line(&p.target.text)));
    s.push_str("  plan only: nothing was run\n");
    if p.tests.is_empty() {
        s.push_str(&format!("  coverage: no aptitude test covers {}\n", p.target.source.display()));
        s.push_str(&add_test_hint(&p.target.source));
    } else {
        let sel = match p.selection.as_str() {
            "path" => "the tests at the given path",
            _ => "covering tests with an assertion that discriminates or lacks data",
        };
        s.push_str(&format!("  tests: {} considered; selection: {sel}\n", p.tests.len()));
        s.push_str(&format!("  {}\n", overlap_line(&p.item_terms, &p.assertion_overlap)));
        let cw = context_width(p.tests.iter().flat_map(|t| &t.assertions));
        s.push_str(&table_head(cw));
        for t in &p.tests {
            let state = match (&t.not_measurable, &t.not_selected) {
                (Some(r), _) => format!("not measurable: {r}"),
                (None, Some(r)) => format!("not selected: {r}"),
                (None, None) => format!("selected, up to {} new run(s)", t.planned_runs),
            };
            let counts = [t.as_is.to_string(), t.without_context.to_string(), t.without_item.to_string()];
            render_rows(&mut s, &t.test, counts, &state, &t.assertions, cw);
        }
        s.push_str(&render_legend(p.tests.iter().flat_map(|t| &t.assertions), &p.stats_config));
    }
    for w in &p.warnings {
        s.push_str(&format!("  warning: {w}\n"));
    }
    s.push_str(&format!("\n  planned: up to {} new runs ({} per arm), {}\n", p.planned_runs, p.runs, render_reuse(&p.reused)));
    s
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
            skill_invoked: None,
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

    fn c(passed: u32, runs: u32) -> Tally {
        Tally { passed, runs }
    }

    fn no_overlap(_: &str) -> Vec<String> {
        Vec::new()
    }

    /// Two runs per arm suffice and a single-run gap counts.
    fn cfg() -> StatsConfig {
        StatsConfig { min_runs: 2, max_p: 1.0, ..Default::default() }
    }

    #[test]
    fn rows_use_the_stats_vocabulary() {
        let r = rows(&recs2(3, 3, 3), &recs2(0, 3, 3), Some(&recs2(0, 3, 3)), &no_overlap, &cfg());
        assert_eq!((r[0].context, r[0].item), (Label::Discriminates, Some(Label::Changed)));
        assert!(r[0].changed());
        // The item column has its own vocabulary: never `guard`.
        assert_eq!((r[1].context, r[1].item), (Label::Guard, Some(Label::Unchanged)));
        // Failing everywhere; too few runs.
        let r = rows(&recs(0, 2), &recs(0, 2), None, &no_overlap, &cfg());
        assert_eq!((r[0].context, r[0].item), (Label::FailsInBoth, None));
        let r = rows(&recs(1, 1), &recs(0, 1), None, &no_overlap, &cfg());
        assert_eq!(r[0].context, Label::InsufficientData);
        let r = rows(&recs(2, 2), &recs(0, 2), Some(&recs(2, 1)), &no_overlap, &cfg());
        assert_eq!(r[0].item, Some(Label::InsufficientData));
        // A variant run missing an assertion counts as a failure of it.
        let v = vec![rec(true, &[]), rec(true, &[("a", true)])];
        let r = rows(&recs(2, 2), &recs(0, 2), Some(&v), &no_overlap, &cfg());
        assert_eq!(r[0].without_item, Some(c(1, 2)));
        assert_eq!(r[0].item, Some(Label::Changed));
    }

    #[test]
    fn verdicts() {
        let t = tref("tests/a.yaml");
        let j = |t: &TestRef, b: &[RunRecord], w: &[RunRecord], v: &[RunRecord]| judge(t, b, w, Some(v), &no_overlap, &cfg());
        // Changed.
        let o = j(&t, &recs(3, 3), &recs(0, 3), &recs(0, 3));
        assert_eq!(o.status, TestStatus::Changed);
        match decide(&[o]) {
            Verdict::Changed { test, assertions } => {
                assert_eq!(test, PathBuf::from("tests/a.yaml"));
                assert_eq!(assertions, vec![AssertionCounts::new("a", c(3, 3), c(0, 3))]);
                assert!((assertions[0].p - 0.1).abs() < 1e-9);
            }
            v => panic!("{v:?}"),
        }
        // No change.
        let o = j(&t, &recs(3, 3), &recs(0, 3), &recs(3, 3));
        let v = decide(std::slice::from_ref(&o));
        assert_eq!(
            v.summary(),
            "no change in discriminating assertions (a): as-is 3/3, without the item 3/3, p=1.00; n=3/arm, low n"
        );
        // Two discriminating assertions with the same counts share one phrase.
        let o2 = j(&t, &recs2(2, 2, 2), &recs2(0, 0, 2), &recs2(2, 2, 2));
        assert_eq!(
            decide(&[o2]).summary(),
            "no change in discriminating assertions (a, b): as-is 2/2, without the item 2/2, p=1.00; n=2/arm, low n"
        );
        // A gap under min_gap is no change; several tests are listed per test.
        let o3 = j(&tref("tests/c.yaml"), &recs(3, 4), &recs(0, 4), &recs(2, 4));
        assert_eq!(o3.status, TestStatus::NoChange);
        assert_eq!(
            decide(&[o.clone(), o3]).summary(),
            "no change in discriminating assertions of 2 tests: tests/a.yaml (a): as-is 3/3, without the item 3/3, p=1.00; \
             tests/c.yaml (a): as-is 3/4, without the item 2/4, p=1.00; n=3/arm, low n"
        );
        // A changing test wins over a no-change one.
        let r = j(&tref("tests/b.yaml"), &recs(3, 3), &recs(0, 3), &recs(1, 3));
        assert!(matches!(decide(&[o, r]), Verdict::Changed { .. }));
        // Nothing discriminates: not measured, with the labels.
        let o = judge(&t, &recs2(2, 0, 2), &recs2(2, 0, 2), None, &no_overlap, &cfg());
        let TestStatus::NotMeasured { reason } = &o.status else { panic!("{o:?}") };
        assert_eq!(reason, "no assertion discriminates (a: guard; b: fails in both)");
        let Verdict::NotMeasured { reason } = decide(&[o]) else { panic!() };
        assert!(reason.starts_with("tests/a.yaml: no assertion discriminates"), "{reason}");
        assert!(matches!(decide(&[]), Verdict::NotMeasured { .. }));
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
        as_is_pass: bool,
        without_pass: bool,
        extra: Vec<(&'static str, bool)>,
    }

    impl Stub {
        fn new(as_is_pass: bool, without_pass: bool) -> Self {
            Stub { calls: AtomicUsize::new(0), kinds: Mutex::new(vec![]), as_is_pass, without_pass, extra: vec![] }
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
                RunKind::AsIs => self.as_is_pass,
                RunKind::WithoutContext => self.without_pass,
                RunKind::WithoutItem => match &job.extra_transforms[0] {
                    Transform::Replace(_, text) => text.contains("pnpm"),
                    t => panic!("{t:?}"),
                },
            };
            let mut assertions = vec![AssertionReport { id: "uses-pnpm".into(), description: "d".into(), passed, message: None }];
            for (id, p) in &self.extra {
                assertions.push(AssertionReport { id: id.to_string(), description: "d".into(), passed: *p, message: None });
            }
            Ok(TestReport { name: "A".into(), assertions, ..Default::default() })
        }
    }

    fn haiku() -> RunSettings {
        RunSettings { model: Some("haiku".into()), ..Default::default() }
    }

    /// In-memory, the tests at a path (everything under tests/).
    fn opts(runs: u32) -> VariantOptions {
        VariantOptions {
            runs,
            cli: haiku(),
            config: Config::default(),
            stats: StatsConfig { min_runs: 1, max_p: 1.0, ..Default::default() },
            persist: false,
            selection: Selection::Tests(vec!["tests/a/t.aptitude.yaml".into()]),
        }
    }

    /// Ledger-backed, with `selection`.
    fn opts_with(runs: u32, selection: Selection) -> VariantOptions {
        VariantOptions { persist: true, selection, ..opts(runs) }
    }

    #[test]
    fn changed_and_no_change() {
        let dir = repo(None);
        let m = model(dir.path());
        let stub = Stub::new(true, false);
        let r = measure(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &opts(3), &stub, &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::Changed { .. }), "{r:?}");
        assert_eq!(stub.calls(), 9);
        assert_eq!(r.savings, Savings { tokens: 5, per: SavingsUnit::Session });

        let stub = Stub::new(true, false);
        let r = measure(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(3), &stub, &|_| {}).unwrap();
        let want = NoChange {
            test: "tests/a/t.aptitude.yaml".into(),
            assertions: vec![AssertionCounts::new("uses-pnpm", c(3, 3), c(3, 3))],
            proxy_only: false,
        };
        assert_eq!(r.verdict, Verdict::NoChange { tests: vec![want] });
        let text = render_text(&r);
        assert!(
            text.contains("no change in discriminating assertions (uses-pnpm): as-is 3/3, without the item 3/3, p=1.00; n=3/arm, low n"),
            "{text}"
        );
        assert!(text.contains("CLAUDE.md:4  - Write clean code."), "{text}");
        assert!(text.contains("discriminates      unchanged"), "{text}");
        assert!(text.contains("no change (n=3/arm, low n)"), "{text}");
        // The legend lists exactly the labels shown.
        assert!(text.contains(Label::Discriminates.why()) && text.contains(Label::Unchanged.why()), "{text}");
        assert!(!text.contains(Label::Guard.why()) && !text.contains("guard"), "{text}");
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["result"], "no_change");
        assert_eq!(json["low_n"], true);
        assert_eq!(json["tests"][0]["status"], "no_change");
        assert_eq!(json["tests"][0]["assertions"][0]["context"]["name"], "discriminates");
        assert_eq!(json["tests"][0]["assertions"][0]["item"]["name"], "unchanged");
        assert_eq!(json["tests"][0]["assertions"][0]["item"]["why"], Label::Unchanged.why());
    }

    #[test]
    fn no_item_runs_when_nothing_discriminates() {
        let dir = repo(None);
        let m = model(dir.path());
        // Steering not detected: as-is and without context run, the item arm does not.
        let stub = Stub::new(true, true);
        let r = measure(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2), &stub, &|_| {}).unwrap();
        let Verdict::NotMeasured { reason } = &r.verdict else { panic!("{r:?}") };
        assert!(reason.contains("no assertion discriminates (uses-pnpm: guard)"), "{reason}");
        assert_eq!(stub.calls(), 4);
        // One always-failing assertion does not block the test.
        let mut stub = Stub::new(true, false);
        stub.extra = vec![("broken", false)];
        let r = measure(&m, dir.path(), "CLAUDE.md#slugkit/filler", &opts(2), &stub, &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::NoChange { .. }), "{r:?}");
        assert!(render_text(&r).contains("fails in both"));
    }

    #[test]
    fn not_measured_without_coverage_or_workspace_copy() {
        // No test covers the source.
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("CLAUDE.md"), CLAUDE_MD);
        let m = model(dir.path());
        let stub = Stub::new(true, false);
        let o = VariantOptions { selection: Selection::Covering, ..opts(2) };
        let r = measure(&m, dir.path(), "CLAUDE.md#slugkit/pnpm", &o, &stub, &|_| {}).unwrap();
        assert_eq!(r.verdict, Verdict::NotMeasured { reason: "no aptitude test covers CLAUDE.md".into() });
        assert!(render_text(&r).contains("from: <relative path to CLAUDE.md>"));
        assert_eq!(stub.calls(), 0);

        // Covered, but the test has no fixture, so it cannot run without its steering.
        let dir = tempfile::tempdir().unwrap();
        let r0 = dir.path();
        write(&r0.join("CLAUDE.md"), CLAUDE_MD);
        write(&r0.join("tests/a/t.aptitude.yaml"), "name: A\nprompt: p\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\nassertions: []\n");
        let r = measure(&model(r0), r0, "CLAUDE.md#slugkit/pnpm", &opts(2), &stub, &|_| {}).unwrap();
        let Verdict::NotMeasured { reason } = &r.verdict else { panic!("{r:?}") };
        assert!(reason.contains("has no `fixture:`"), "{reason}");
        assert_eq!(stub.calls(), 0);
    }

    #[test]
    fn ledger_reuse_tops_up_partial_data() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let path = |n| opts_with(n, Selection::Tests(vec!["tests/a/t.aptitude.yaml".into()]));
        let stub = Stub::new(true, false);
        let r = measure(&m, &root, "CLAUDE.md#slugkit/filler", &path(2), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 6);
        assert_eq!((r.stats.new_runs, r.stats.reused_runs), (6, 0));
        let led = ledger::read(&root);
        assert_eq!(led.len(), 6);
        assert!(led.iter().all(|r| r.source == "run" && r.model.as_deref() == Some("haiku")));
        assert_eq!(led[0].arm, Arm::AsIs);
        assert_eq!(led[5].arm, Arm::Variant { item_id: "CLAUDE.md#slugkit/filler".into() });

        // Rerun: everything reused.
        let stub = Stub::new(true, false);
        let r2 = measure(&m, &root, "CLAUDE.md#slugkit/filler", &path(2), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 0);
        assert_eq!(r2.verdict, r.verdict);
        assert_eq!(r2.stats.reused_by_source, BTreeMap::from([("run".to_string(), 6)]));
        assert!(render_text(&r2).contains("runs: 0 new, 6 reused from the ledger (6 from run; models: haiku 6; 6 stored (logs gone))"));

        // --runs 3: the 2 cached runs per arm count; one run per arm tops them up.
        let stub = Stub::new(true, false);
        let r3 = measure(&m, &root, "CLAUDE.md#slugkit/filler", &path(3), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);
        assert_eq!((r3.stats.new_runs, r3.stats.reused_runs), (3, 6));

        // A different item reuses as-is / without context, runs only its own arm.
        let stub = Stub::new(true, false);
        measure(&m, &root, "CLAUDE.md#slugkit/pnpm", &path(3), &stub, &|_| {}).unwrap();
        assert_eq!(*stub.kinds.lock().unwrap(), vec![RunKind::WithoutItem; 3]);

        // Editing the steering invalidates every arm.
        write(&root.join("CLAUDE.md"), &format!("{CLAUDE_MD}- More.\n"));
        let stub = Stub::new(true, false);
        measure(&m, &root, "CLAUDE.md#slugkit/filler", &path(1), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);

        // Ledger off: nothing read, nothing written.
        let before = ledger::read(&root).len();
        let stub = Stub::new(true, false);
        measure(&m, &root, "CLAUDE.md#slugkit/filler", &VariantOptions { persist: false, ..path(1) }, &stub, &|_| {})
            .unwrap();
        assert_eq!((stub.calls(), ledger::read(&root).len()), (3, before));
    }

    #[test]
    fn model_resolution_for_reuse() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let id = "CLAUDE.md#slugkit/filler";
        let with = |cli: RunSettings, config: Config| VariantOptions {
            cli,
            config,
            ..opts_with(1, Selection::Tests(vec!["tests/a/t.aptitude.yaml".into()]))
        };
        // Runs with --model haiku.
        measure(&m, &root, id, &with(haiku(), Config::default()), &Stub::new(true, false), &|_| {}).unwrap();

        // No model anywhere: the haiku runs are reused, and the report says so.
        let stub = Stub::new(true, false);
        let r = measure(&m, &root, id, &with(RunSettings::default(), Config::default()), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 0);
        assert_eq!(r.stats.reused_by_model, BTreeMap::from([("haiku".to_string(), 3)]));

        // A config default of haiku resolves like --model haiku: reused.
        let mut cfg = Config::default();
        cfg.defaults.model = Some("haiku".into());
        let stub = Stub::new(true, false);
        measure(&m, &root, id, &with(RunSettings::default(), cfg.clone()), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 0);

        // Another model (CLI over config): nothing reused, and new runs carry it.
        let stub = Stub::new(true, false);
        let sonnet = RunSettings { model: Some("sonnet".into()), ..Default::default() };
        measure(&m, &root, id, &with(sonnet, cfg), &stub, &|_| {}).unwrap();
        assert_eq!(stub.calls(), 3);
        assert!(ledger::read(&root).iter().rev().take(3).all(|r| r.model.as_deref() == Some("sonnet")));

        // The test file's model beats config defaults.
        write(&root.join("tests/a/t.aptitude.yaml"), &format!("{TEST_A}model: opus\n"));
        let (_, topts) = crate::yaml::load_test_with_options(&root.join("tests/a/t.aptitude.yaml")).unwrap();
        let mut cfg = Config::default();
        cfg.defaults.model = Some("haiku".into());
        assert_eq!(resolved_settings(&cfg, &topts, &RunSettings::default()).model.as_deref(), Some("opus"));
    }

    #[test]
    fn covering_selection_skips_tests_that_cannot_discriminate() {
        let checks_pnpm = "name: B\nprompt: p\nfixture: fixture\ncontext: [{path: CLAUDE.md, from: ../../CLAUDE.md}]\n\
             assertions:\n  - id: uses-pnpm\n    tool: Bash\n    params: { command: \"^pnpm install\" }\n";
        let dir = repo(Some(checks_pnpm));
        let root = dir.path().canonicalize().unwrap();
        write(&root.join("CLAUDE.md"), "# slugkit\n\n- Use `pnpm`.\n- Write clean code.\n");
        let mut m = model(&root);
        m.items[1].text = "- Use `pnpm`.".into();
        let covering = opts_with(1, Selection::Covering);

        // Nothing measured yet: both covering tests are selected (overlap is information only).
        let p = plan(&m, &root, "CLAUDE.md#slugkit/pnpm", &covering).unwrap();
        assert_eq!(p.tests.len(), 2);
        assert!(p.tests.iter().all(|t| t.not_selected.is_none()), "{p:?}");
        assert_eq!(p.planned_runs, 6);
        assert_eq!(p.assertion_overlap, ["pnpm"]);

        // tests/b measured as not discriminating (guard): it is no longer selected.
        let blind = Stub::new(true, true);
        let o_b = VariantOptions {
            selection: Selection::Tests(vec!["tests/b/t.aptitude.yaml".into()]),
            stats: StatsConfig { min_runs: 1, max_p: 1.0, ..Default::default() },
            ..covering.clone()
        };
        measure(&m, &root, "CLAUDE.md#slugkit/pnpm", &o_b, &blind, &|_| {}).unwrap();
        assert_eq!(blind.calls(), 2);
        let covering1 = VariantOptions { stats: o_b.stats, ..covering.clone() };
        let p = plan(&m, &root, "CLAUDE.md#slugkit/pnpm", &covering1).unwrap();
        let b = p.tests.iter().find(|t| t.test.ends_with("b/t.aptitude.yaml")).unwrap();
        assert_eq!(b.not_selected.as_deref(), Some("no assertion discriminates (uses-pnpm: guard)"), "{b:?}");
        assert!(render_plan_text(&p).contains("not selected: no assertion discriminates"));

        // The real run skips it and runs tests/a only.
        let stub = Stub::new(true, false);
        let r = measure(&m, &root, "CLAUDE.md#slugkit/pnpm", &covering1, &stub, &|_| {}).unwrap();
        assert_eq!((r.tests.len(), r.skipped.len(), stub.calls()), (1, 1, 3));
        assert!(matches!(r.verdict, Verdict::Changed { .. }), "{r:?}");
        // A path runs it anyway.
        let stub = Stub::new(true, false);
        let r = measure(&m, &root, "CLAUDE.md#slugkit/filler", &o_b, &stub, &|_| {}).unwrap();
        assert_eq!((r.tests.len(), r.selection.as_str()), (1, "path"));
    }

    /// `repo(None)` plus tests/s, which installs skill `s` and whose only assertion
    /// (`uses-pnpm`) names a file that exists only inside the skill.
    fn repo_with_skill_test() -> tempfile::TempDir {
        let dir = repo(None);
        let r = dir.path();
        write(&r.join("skills/s/SKILL.md"), "---\nname: s\n---\n");
        write(&r.join("skills/s/scripts/terminus.py"), "");
        write(&r.join("tests/s/fixture/x"), "x");
        write(
            &r.join("tests/s/t.aptitude.yaml"),
            "name: S\nprompt: p\nfixture: fixture\ncontext:\n  - {path: CLAUDE.md, from: ../../CLAUDE.md}\n  - {path: .claude/skills/s, from: ../../skills/s}\nassertions:\n  - id: uses-pnpm\n    tool: Bash\n    params: { command: \"terminus\\\\.py\" }\n",
        );
        dir
    }

    #[test]
    fn invocation_proxies_are_marked_and_qualify_no_change() {
        let dir = repo_with_skill_test();
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let o = VariantOptions { selection: Selection::Tests(vec!["tests/s/t.aptitude.yaml".into()]), ..opts(3) };
        let r = measure(&m, &root, "CLAUDE.md#slugkit/filler", &o, &Stub::new(true, false), &|_| {}).unwrap();
        let Verdict::NoChange { tests } = &r.verdict else { panic!("{r:?}") };
        assert!(tests[0].proxy_only);
        assert!(r.tests[0].assertions[0].proxy);
        assert!(r.verdict.summary().contains(PROXY_ONLY), "{}", r.verdict.summary());
        let text = render_text(&r);
        assert!(text.contains("discriminates, invocation-proxy  unchanged"), "{text}");
        assert!(text.contains(Label::InvocationProxy.why()), "{text}");
        // A changed verdict is not qualified.
        let r = measure(&m, &root, "CLAUDE.md#slugkit/pnpm", &o, &Stub::new(true, false), &|_| {}).unwrap();
        assert!(matches!(r.verdict, Verdict::Changed { .. }) && !r.verdict.summary().contains(PROXY_ONLY), "{r:?}");
    }

    #[test]
    fn covering_selection_skips_tests_whose_skill_never_fired() {
        let dir = repo_with_skill_test();
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        // Run tests/s as-is (the stub's runs have no session log: the skill never fired).
        let only_s = opts_with(3, Selection::Tests(vec!["tests/s/t.aptitude.yaml".into()]));
        measure(&m, &root, "CLAUDE.md#slugkit/filler", &only_s, &Stub::new(true, false), &|_| {}).unwrap();
        assert!(ledger::read(&root).iter().filter(|r| r.arm == Arm::AsIs).all(|r| r.skill_invoked == Some(false)));

        let covering = opts_with(3, Selection::Covering);
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &covering).unwrap();
        let s = p.tests.iter().find(|t| t.test.starts_with("tests/s")).unwrap();
        assert_eq!(s.not_selected.as_deref(), Some("skill never invoked in 3 as-is runs"));
        let a = p.tests.iter().find(|t| t.test.starts_with("tests/a")).unwrap();
        assert_eq!(a.not_selected, None);

        let stub = Stub::new(true, false);
        let r = measure(&m, &root, "CLAUDE.md#slugkit/filler", &covering, &stub, &|_| {}).unwrap();
        assert_eq!(r.skipped.len(), 1);
        assert_eq!(r.skipped[0].reason, "skill never invoked in 3 as-is runs");
        assert_eq!(r.tests.len(), 1);
        assert!(render_text(&r).contains("tests/s/t.aptitude.yaml: skill never invoked in 3 as-is runs"));
        // A path runs it anyway.
        let stub = Stub::new(true, false);
        measure(&m, &root, "CLAUDE.md#slugkit/pnpm", &only_s, &stub, &|_| {}).unwrap();
        assert!(stub.calls() > 0);
    }

    #[test]
    fn plan_reports_reuse_without_running() {
        let dir = repo(None);
        let root = dir.path().canonicalize().unwrap();
        let m = model(&root);
        let o = opts_with(2, Selection::Covering);
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &o).unwrap();
        assert_eq!((p.planned_runs, p.reused.reused_runs), (6, 0));
        assert!(!ledger::path(&root).exists(), "a plan must not write the ledger");

        // After a run of another item, as-is and without context are cached (partial for
        // --runs 3): only the top-up and the item arm are left.
        measure(&m, &root, "CLAUDE.md#slugkit/pnpm", &o, &Stub::new(true, false), &|_| {}).unwrap();
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &o).unwrap();
        assert_eq!((p.planned_runs, p.reused.reused_runs), (2, 4));
        assert_eq!(p.tests[0].assertions[0].context, Label::Discriminates);
        let o3 = VariantOptions { runs: 3, ..o.clone() };
        let p = plan(&m, &root, "CLAUDE.md#slugkit/filler", &o3).unwrap();
        assert_eq!((p.planned_runs, p.reused.reused_runs), (5, 4));
        let text = render_plan_text(&p);
        assert!(text.contains("plan only: nothing was run"), "{text}");
        assert!(text.contains("planned: up to 5 new runs (3 per arm), 4 reused from the ledger (4 from run; models: haiku 4; 4 stored (logs gone))"), "{text}");

        // No covering test: the add-a-test hint.
        let empty = tempfile::tempdir().unwrap();
        write(&empty.path().join("CLAUDE.md"), CLAUDE_MD);
        let p = plan(&model(empty.path()), empty.path(), "CLAUDE.md#slugkit/pnpm", &o).unwrap();
        assert!(p.tests.is_empty() && p.planned_runs == 0);
        assert!(render_plan_text(&p).contains("no aptitude test covers CLAUDE.md"));
    }

    #[test]
    fn steering_hash_covers_fixture_settings_and_symlinks() {
        let dir = repo(None);
        let r = dir.path();
        let test_path = r.join("tests/a/t.aptitude.yaml");
        let (test, topts) = crate::yaml::load_test_with_options(&test_path).unwrap();
        let cfg = Config::default();
        let none = RunSettings::default();
        let h = |cfg: &Config| steering_hash(&test_path, &topts, &resolved_settings(cfg, &topts, &none));
        let h0 = h(&cfg);
        assert_eq!(h0, h(&cfg));

        // A fixture file that is not part of `context:`.
        write(&r.join("tests/a/fixture/package.json"), "{\"name\": \"x\"}");
        let h1 = h(&cfg);
        assert_ne!(h0, h1);

        // A config default (resolved through the same precedence as a plain run).
        let mut cfg2 = Config::default();
        cfg2.defaults.permission_mode = Some("acceptEdits".into());
        assert_ne!(h1, h(&cfg2));
        // The model resolves into the settings too, and Steering::hash matches it.
        let with_haiku = resolved_settings(&cfg, &topts, &haiku());
        assert_ne!(steering_hash(&test_path, &topts, &with_haiku), h1);
        let s = Steering::new(&test, &test_path, &topts, resolved_settings(&cfg, &topts, &none));
        assert_eq!(s.hash(None), format!("{h1:08x}"));
        assert_eq!(s.hash(Some("haiku")), format!("{:08x}", steering_hash(&test_path, &topts, &with_haiku)));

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

    /// `input_hash` covers what the agent sees (prompt, fixture, context, settings), not
    /// the assertions or the test name; each part changes on its own.
    #[test]
    fn input_hash_is_what_the_agent_sees() {
        let dir = repo(None);
        let r = dir.path();
        let test_path = r.join("tests/a/t.aptitude.yaml");
        let inputs = || {
            let (test, topts) = crate::yaml::load_test_with_options(&test_path).unwrap();
            let settings = resolved_settings(&Config::default(), &topts, &RunSettings::default());
            (inputs(&test, &test_path, &topts, &settings), steering_hash(&test_path, &topts, &settings))
        };
        let (i0, s0) = inputs();
        write(&test_path, &TEST_A.replace("name: A", "name: B").replace("assertions: []", "assertions: [{tool: Read}]"));
        let (i1, s1) = inputs();
        assert_eq!(i1, i0, "assertions and name are not inputs");
        assert_ne!(s1, s0, "the older steering_hash covers the whole test file");
        write(&test_path, &TEST_A.replace("prompt: p", "prompt: q"));
        assert_eq!(inputs().0.changed(&i0), ["prompt"]);
        write(&test_path, TEST_A);
        write(&r.join("tests/a/fixture/package.json"), "{\"a\":1}");
        assert_eq!(inputs().0.changed(&i0), ["fixture"]);
        write(&r.join("CLAUDE.md"), "# other\n");
        assert_eq!(inputs().0.changed(&i0), ["context", "fixture"]);
        write(&test_path, &TEST_A.replace("assertions", "model: haiku\nassertions"));
        assert!(inputs().0.changed(&i0).contains(&"settings"));
    }

    /// Reuse keys on `input_hash`; reused runs get the current assertions evaluated on
    /// their session logs, or their stored results when the log is gone (then only while
    /// the test file is unchanged).
    #[test]
    fn reuse_reevaluates_current_assertions_on_logs() {
        let dir = repo(None);
        let r = dir.path();
        let test_path = r.join("tests/a/t.aptitude.yaml");
        let with = |a: &str| TEST_A.replace("assertions: []", &format!("assertions:\n{a}"));
        write(&test_path, &with("  - {id: lists, tool: Bash, params: {command: '^ls'}}\n"));
        let log = r.join("logs/s1.jsonl");
        ledger::test_log::write(&log, "/w", &[("Bash", serde_json::json!({"command": "ls -la"}), "ok")]);
        let setup = || {
            let (test, topts) = crate::yaml::load_test_with_options(&test_path).unwrap();
            let settings = resolved_settings(&Config::default(), &topts, &RunSettings::default());
            Steering::new(&test, &test_path, &topts, settings)
        };
        let s = setup();
        let rel = PathBuf::from("tests/a/t.aptitude.yaml");
        let mut rec = ledger::RunRecord {
            v: ledger::VERSION,
            ts: 1,
            source: "run".into(),
            test_path: rel.clone(),
            test_name: "A".into(),
            arm: Arm::AsIs,
            steering_hash: s.hash(None),
            model: None,
            session_log: Some(log.clone()),
            passed: false,
            assertions: vec![AssertionResult { id: "lists".into(), passed: false }],
            skill_invoked: None,
            skills_invoked: vec![],
            tokens: None,
            usage: None,
            input_hash: Some(s.inputs(None).hash()),
            inputs: Some(s.inputs(None)),
            facts: None,
            truncated: false,
        };
        let mut store = Store::open(r, true);
        store.add(rec.clone()).unwrap();
        let eval = LogEval::load(&test_path);
        let got = store.runs(&rel, &Arm::AsIs, &s, 5, eval.as_ref());
        assert_eq!(got.len(), 1);
        assert!(!got[0].stored && got[0].record.passed, "re-evaluated on the log: {got:?}");

        // A new assertion: the input hash is unchanged, the run is reused and judged by it.
        write(&test_path, &with("  - {id: lists, tool: Bash, params: {command: '^ls'}}\n  - {id: reads, tool: Read}\n"));
        let s2 = setup();
        let eval = LogEval::load(&test_path);
        let got = store.runs(&rel, &Arm::AsIs, &s2, 5, eval.as_ref());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].record.assertions.iter().map(|a| (a.id.as_str(), a.passed)).collect::<Vec<_>>(), [("lists", true), ("reads", false)]);

        // The log gone: stored results, and only for the test file they were recorded with.
        std::fs::remove_file(&log).unwrap();
        assert!(store.runs(&rel, &Arm::AsIs, &s2, 5, eval.as_ref()).is_empty());
        write(&test_path, &with("  - {id: lists, tool: Bash, params: {command: '^ls'}}\n"));
        let got = store.runs(&rel, &Arm::AsIs, &setup(), 5, LogEval::load(&test_path).as_ref());
        assert!(got[0].stored && !got[0].record.passed);
        let mut stats = RunStats::default();
        stats.reuse(&got);
        assert_eq!(reuse_basis(stats.reused_runs, stats.reused_stored), "1 stored (logs gone)");
        assert_eq!(reuse_basis(3, 1), "re-evaluated on logs, 1 stored (logs gone)");

        // A legacy record (no input_hash) still matches on steering_hash.
        rec.input_hash = None;
        rec.inputs = None;
        let legacy = Store { root: r.to_path_buf(), persist: false, records: vec![rec] };
        assert_eq!(legacy.runs(&rel, &Arm::AsIs, &setup(), 5, None).len(), 1);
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

        // Relative to the cwd.
        write(&root.join("db/CLAUDE.md"), "# db\n\n- Use migrations.\n");
        let mut m = m;
        let mut db = item("db/CLAUDE.md#db/migrations", 3, "- Use migrations.");
        db.source = "db/CLAUDE.md".into();
        m.items.push(db);
        let cwd = root.join("db");
        assert_eq!(resolve_target(&m, &root, &cwd, "CLAUDE.md:3").unwrap().id, "db/CLAUDE.md#db/migrations");
        assert_eq!(resolve_target(&m, &root, &cwd, "../CLAUDE.md:3").unwrap().id, "CLAUDE.md#slugkit/pnpm");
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
        assert_eq!(item_terms(&i), ["remind", "add", "scripts/notify.sh", "--at", "readme.md", "the prompt as an instruction"]);
        assert!(item_terms(&bullet("- Write clean code.", vec![])).is_empty());
        let fenced = bullet("Example:\n```\nremind add --at 3pm \"call mom\"\n```", vec![]);
        assert_eq!(item_terms(&fenced), ["remind", "add", "--at", "3pm", "call", "mom"]);
    }

    #[test]
    fn overlap_matches_tokens_paths_and_phrases() {
        let terms: Vec<String> =
            ["add", "--at", "scripts/notify.sh", "the prompt as an instruction", "remind"].map(String::from).into();
        let texts = vec!["^pnpm (add|install)".to_string(), "--at\\s+\\d".to_string()];
        assert_eq!(overlap(&terms, &texts), ["add", "--at"]);
        assert_eq!(overlap(&terms, &["notify\\.sh".to_string()]), ["scripts/notify.sh"]);
        assert_eq!(overlap(&terms, &["Should write The prompt as an instruction".to_string()]), ["the prompt as an instruction"]);
        assert!(overlap(&terms, &["address reminders".to_string()]).is_empty());
        let pnpm: Vec<String> = vec!["pnpm".into(), "test".into()];
        assert_eq!(overlap(&pnpm, &["\\bpnpm (run )?test\\b".to_string()]), ["pnpm", "test"]);
        let i = bullet("- Run scripts with `pnpm <script>` (e.g. `pnpm test`).", vec![]);
        assert_eq!(item_terms(&i), ["pnpm", "test"]);
        let i = bullet(
            "**Write the prompt as an instruction.** \"Check the passport expiry date and start the\nrenewal\" is useful; \"passport reminder\" is not.",
            vec![],
        );
        let t = item_terms(&i);
        assert_eq!(t, ["check the passport expiry date and start the renewal", "passport reminder"]);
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

    /// Live: the filler line and the pnpm line of `tests/fixtures/prune` with haiku, 2 runs
    /// per arm. Needs `claude` installed and logged in.
    #[test]
    #[ignore]
    fn live_variant_fixture() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prune");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        copy_dir(&src, &root);
        let root = root.canonicalize().unwrap();
        let cfg = crate::lint::LintConfig::load(&root.join(".aptitude.yaml")).unwrap();
        let m = crate::steering::build(&root, &cfg.steering).unwrap();
        let filler = resolve_target(&m, &root, &root, "CLAUDE.md:4").unwrap().id.clone();
        let pnpm = resolve_target(&m, &root, &root, "CLAUDE.md:3").unwrap().id.clone();
        let o = VariantOptions { runs: cfg.prune.runs, persist: true, selection: Selection::Covering, ..opts(2) };
        let runner = LiveRunner { config: Config::default() };
        for id in [filler, pnpm] {
            let r = measure(&m, &root, &id, &o, &runner, &|l| eprintln!("  {l}")).unwrap();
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
