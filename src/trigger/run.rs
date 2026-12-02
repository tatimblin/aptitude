//! Planning, budgeting and executing trigger runs.
//!
//! Cost (see FACTS.md section 7):
//! - Runs default to `--max-turns 1`: a skill that fires does so on the first API call.
//! - Each skill runs in deterministic workspace slots (`$TMPDIR/aptitude-trigger-<hash>-<slot>`,
//!   one per worker), created once per `execute` and reused by its prompts, so runs share
//!   Claude Code's cwd-dependent prompt cache. Order: one warm-up run, then the first run of
//!   every prompt in parallel, then the repeats, then confirmation reruns.
//! - A prompt whose key (skill dir content, sibling frontmatter, prompt text, model, Claude
//!   Code version, max turns) matches earlier ledger runs reuses them instead of running.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context};

use super::detect::{analyze_trace, builtins_in, RunEvidence};
use super::prompts::TriggerPrompts;
use super::report::{PromptKind, PromptReport, Rate, SkillReport, TriggerReport};
use super::skills::TriggerSkill;
use crate::agents::{AgentHarness, AgentOptions, AgentType, ExecutionConfig};
use crate::ledger::{RunFacts, RunRecord, Usage};
use crate::workspace::SlotDir;

/// Most agent runs executed at once.
pub const MAX_PARALLEL: usize = 4;

/// Tools the agent may not use during trigger runs: they only need to decide.
pub const DISALLOWED_TOOLS: &[&str] = &["Bash", "Edit", "Write", "NotebookEdit"];

/// The skills and prompts to run, and how many times each.
#[derive(Debug, Clone)]
pub struct TriggerPlan {
    /// Skills under test with their prompts.
    pub skills: Vec<(TriggerSkill, TriggerPrompts)>,
    /// Runs per prompt.
    pub runs: u32,
}

impl TriggerPlan {
    /// Number of prompts across all skills.
    pub fn prompt_count(&self) -> usize {
        self.skills.iter().map(|(_, p)| p.len()).sum()
    }

    /// Total runs: prompts × runs, over all skills (reused ledger runs included).
    pub fn total_runs(&self) -> u64 {
        self.prompt_count() as u64 * self.runs as u64
    }

    /// One-line plan, e.g. `Running 48 runs (16 prompts × 3) for volo-sports…`.
    pub fn describe(&self) -> String {
        self.describe_with(&Reuse::default())
    }

    /// One-line plan counting `reuse`, e.g. `Running 40 runs (16 prompts × 3; 8 reused from
    /// the ledger) for volo-sports…`.
    pub fn describe_with(&self, reuse: &Reuse) -> String {
        let names: Vec<&str> = self.skills.iter().map(|(s, _)| s.name.as_str()).collect();
        let reused = reuse.reused_runs(self);
        let note = match reused {
            0 => String::new(),
            n => format!("; {n} reused from the ledger"),
        };
        format!(
            "Running {} runs ({} prompts × {}{note}) for {}…",
            self.total_runs() - reused,
            self.prompt_count(),
            self.runs,
            names.join(", ")
        )
    }

    /// Refuse a plan over the spend cap.
    pub fn check_budget(&self, max_runs: u32) -> anyhow::Result<()> {
        self.check_budget_with(max_runs, &Reuse::default())
    }

    /// Refuse a plan whose new runs (reused ones do not count) are over the spend cap.
    pub fn check_budget_with(&self, max_runs: u32, reuse: &Reuse) -> anyhow::Result<()> {
        let total = self.total_runs() - reuse.reused_runs(self);
        if total > max_runs as u64 {
            bail!(
                "refusing to start {total} agent runs ({} prompts × {}): the cap is {max_runs}. \
                 Lower --runs, trim the prompts, or raise `trigger.max_runs` in \
                 .aptitude.yaml.",
                self.prompt_count(),
                self.runs
            );
        }
        Ok(())
    }
}

/// How the runs are executed.
#[derive(Debug, Clone, Default)]
pub struct TriggerRunOptions {
    /// `--max-turns` for each run.
    pub max_turns: u32,
    /// Model override.
    pub model: Option<String>,
    /// Also install these skills (siblings) in every workspace.
    pub siblings: Vec<TriggerSkill>,
    /// Most runs at once (0 = [`MAX_PARALLEL`]).
    pub parallel: usize,
    /// Let the user's own MCP servers load (`defaults: { mcp: allow }` in `.aptitude.yaml`).
    /// Default false: runs pass `--strict-mcp-config`.
    pub allow_mcp: bool,
    /// Extra runs for each prompt whose first-pass outcome disagreed with its expectation
    /// (`trigger.confirm_runs`); 0 disables the confirmation pass.
    pub confirm_runs: u32,
    /// Spend cap over both passes (0 = none). The first pass is checked by
    /// [`TriggerPlan::check_budget_with`]; confirmation runs past the cap are skipped.
    pub max_runs: u32,
    /// Append one [`crate::ledger::RunRecord`] per run here (`None`: no ledger).
    pub ledger: Option<crate::ledger::LedgerTarget>,
    /// Reuse ledger runs of unchanged prompts (`trigger.reuse`); needs `ledger`.
    pub reuse: bool,
    /// Environment for the agent process (the prompt-cache TTL, `run.cache_ttl`).
    pub env: Vec<(String, String)>,
}

/// `(skill index, kind, prompt index)`.
pub type PromptId = (usize, PromptKind, usize);

/// The reuse key of every prompt: an 8-hex hash of the skill dir's content, the siblings'
/// name and description (what the listing shows), the prompt text and kind, the model,
/// `--max-turns`, MCP isolation and the Claude Code version. It is the trigger run's
/// `steering_hash` in the ledger.
pub fn prompt_keys(plan: &TriggerPlan, opts: &TriggerRunOptions) -> HashMap<PromptId, String> {
    let version = crate::agents::claude_version().unwrap_or_default();
    let mut out = HashMap::new();
    for (si, (skill, prompts)) in plan.skills.iter().enumerate() {
        let mut siblings: Vec<String> = opts
            .siblings
            .iter()
            .filter(|s| s.name != skill.name)
            .map(|s| format!("{}\u{1}{}", s.name, s.description))
            .collect();
        siblings.sort();
        let base = format!(
            "trigger-v2\u{1}{:?}\u{1}{}\u{1}{}\u{1}{version}\u{1}{}",
            opts.model,
            opts.max_turns,
            opts.allow_mcp,
            siblings.join("\u{2}")
        );
        let dir_hash = crate::ledger::content_hash(&[&base], &[skill.dir.as_path()]);
        for (kind, list) in [(PromptKind::Should, &prompts.should), (PromptKind::ShouldNot, &prompts.should_not)] {
            for (pi, text) in list.iter().enumerate() {
                let k = crate::ledger::content_hash(&[&dir_hash, expect_label(kind), text], &[]);
                out.insert((si, kind, pi), k);
            }
        }
    }
    out
}

fn expect_label(kind: PromptKind) -> &'static str {
    match kind {
        PromptKind::Should => "should",
        PromptKind::ShouldNot => "should_not",
    }
}

/// Earlier ledger runs each prompt can reuse, newest first.
#[derive(Debug, Clone, Default)]
pub struct Reuse {
    /// Matching records per prompt, newest first.
    pub by_prompt: HashMap<PromptId, Vec<RunRecord>>,
}

impl Reuse {
    /// Find the reusable runs of `plan`: none unless `opts.reuse` and `opts.ledger` are set.
    pub fn find(plan: &TriggerPlan, opts: &TriggerRunOptions) -> Reuse {
        let Some(target) = opts.ledger.as_ref().filter(|_| opts.reuse) else { return Reuse::default() };
        if !crate::ledger::enabled(&target.root) {
            return Reuse::default();
        }
        let records = crate::ledger::read(&target.root);
        Self::from_records(plan, &prompt_keys(plan, opts), &records)
    }

    /// Match `records` against the prompt `keys`.
    pub fn from_records(plan: &TriggerPlan, keys: &HashMap<PromptId, String>, records: &[RunRecord]) -> Reuse {
        let mut by_key: HashMap<(&str, &str, &str), Vec<&RunRecord>> = HashMap::new();
        for r in records.iter().rev() {
            if let crate::ledger::Arm::Trigger { skill, expect } = &r.arm {
                by_key.entry((skill, expect, &r.steering_hash)).or_default().push(r);
            }
        }
        let mut by_prompt = HashMap::new();
        for (&(si, kind, pi), key) in keys {
            let name = plan.skills[si].0.name.as_str();
            if let Some(recs) = by_key.get(&(name, expect_label(kind), key.as_str())) {
                by_prompt.insert((si, kind, pi), recs.iter().map(|r| (*r).clone()).collect());
            }
        }
        Reuse { by_prompt }
    }

    /// Records available for `id`.
    pub fn available(&self, id: PromptId) -> usize {
        self.by_prompt.get(&id).map_or(0, Vec::len)
    }

    /// First-pass runs covered by the ledger: per prompt, at most `plan.runs`.
    pub fn reused_runs(&self, plan: &TriggerPlan) -> u64 {
        self.by_prompt.values().map(|v| v.len().min(plan.runs as usize) as u64).sum()
    }
}

/// Per-skill ledger fields: the repo-relative prompts file, and each prompt's key.
struct LedgerCtx<'a> {
    target: &'a crate::ledger::LedgerTarget,
    test_paths: Vec<PathBuf>,
    keys: HashMap<PromptId, String>,
}

impl<'a> LedgerCtx<'a> {
    fn new(plan: &TriggerPlan, opts: &'a TriggerRunOptions, keys: HashMap<PromptId, String>) -> Option<Self> {
        let target = opts.ledger.as_ref()?;
        let root = &target.root;
        let loc = crate::config::Config::find(root)
            .ok()
            .map(|cfg| super::PromptsLocation::from_config(cfg.file(), root, &cfg.trigger.prompts));
        let test_paths = plan
            .skills
            .iter()
            .map(|(skill, _)| match loc.as_ref().and_then(|l| l.existing(skill)) {
                Some(p) => crate::evidence::rel_to(root, &p),
                None => crate::evidence::rel_to(root, &skill.dir.join("SKILL.md")),
            })
            .collect();
        Some(Self { target, test_paths, keys })
    }

    fn record(&self, plan: &TriggerPlan, job: &Job, run: &RunOutput, model: Option<String>) {
        let (skill, _) = &plan.skills[job.skill];
        let should = job.kind == PromptKind::Should;
        let ev = &run.evidence;
        let arm = crate::ledger::Arm::Trigger { skill: skill.name.clone(), expect: expect_label(job.kind).into() };
        let key = self.keys.get(&(job.skill, job.kind, job.prompt)).cloned().unwrap_or_default();
        let record = RunRecord {
            session_log: run.session_log.clone(),
            passed: ev.triggered == should,
            skill_invoked: Some(ev.triggered),
            skills_invoked: ev.skills_invoked.clone(),
            usage: Some(run.usage),
            facts: run.facts.clone(),
            ..RunRecord::new(&self.target.source, self.test_paths[job.skill].clone(), skill.name.clone(), arm, key, model)
        };
        if let Some(w) = crate::ledger::append_record(&self.target.root, &record) {
            eprintln!("warning: {w}");
        }
    }
}

/// One run's result.
#[derive(Debug, Clone)]
pub struct RunResult {
    /// Index into [`TriggerPlan::skills`].
    pub skill: usize,
    /// Should or should not.
    pub kind: PromptKind,
    /// Index into that kind's prompt list.
    pub prompt: usize,
    /// What the session showed, or why the run failed.
    pub outcome: Result<RunEvidence, String>,
    /// Token usage by kind (zero for failed runs).
    pub usage: Usage,
    /// The model id from the session log (prices `usage`).
    pub model_id: Option<String>,
    /// Taken from the ledger instead of run.
    pub reused: bool,
}

impl RunResult {
    /// A view of a reused ledger record: the evidence from the record, the listing (and,
    /// for records without facts, the model id) from its main session log, decoded once,
    /// when the log still exists (else assumed listed, since the log is gone).
    fn from_record(id: PromptId, name: &str, r: &RunRecord) -> RunResult {
        let log = r.session_log.as_deref().and_then(|p| std::fs::read_to_string(p).ok());
        let trace = log.map(|l| crate::trace::decode_claude(&l, Some(&[])));
        let listed = match &trace {
            Some(t) => t.listed(),
            None => vec![name.to_string()],
        };
        let model_id = r.facts.as_ref().and_then(|f| f.model_id.clone()).or_else(|| trace?.meta.model_id);
        RunResult {
            skill: id.0,
            kind: id.1,
            prompt: id.2,
            outcome: Ok(RunEvidence {
                triggered: r.skill_invoked.unwrap_or(false),
                skills_invoked: r.skills_invoked.clone(),
                listed,
                tokens: r.raw_tokens().unwrap_or(0),
                max_turns_reached: false,
            }),
            usage: r.usage.unwrap_or_default(),
            model_id,
            reused: true,
        }
    }
}

#[derive(Debug, Clone)]
struct Job {
    skill: usize,
    kind: PromptKind,
    prompt: usize,
}

/// What [`run_once`] returns: everything read from the run's session, decoded once.
struct RunOutput {
    evidence: RunEvidence,
    usage: Usage,
    model_id: Option<String>,
    session_log: Option<PathBuf>,
    /// The ledger record's facts.
    facts: Option<RunFacts>,
}

/// Every prompt in plan order.
fn prompt_ids(plan: &TriggerPlan) -> Vec<PromptId> {
    let mut out = Vec::new();
    for (si, (_, p)) in plan.skills.iter().enumerate() {
        for (kind, list) in [(PromptKind::Should, &p.should), (PromptKind::ShouldNot, &p.should_not)] {
            for pi in 0..list.len() {
                out.push((si, kind, pi));
            }
        }
    }
    out
}

/// Every first-pass run, prompt by prompt (no reuse).
#[cfg(test)]
fn jobs(plan: &TriggerPlan) -> Vec<Job> {
    let (warm, first, repeats) = phases(plan, &Reuse::default());
    warm.into_iter().chain(first).chain(repeats).collect()
}

/// The first-pass runs not covered by `reuse`, in three phases: one warm-up run, the first
/// run of every other prompt (run in parallel), then the repeats.
fn phases(plan: &TriggerPlan, reuse: &Reuse) -> (Vec<Job>, Vec<Job>, Vec<Job>) {
    let mut first = Vec::new();
    let mut repeats = Vec::new();
    for (si, kind, pi) in prompt_ids(plan) {
        let need = (plan.runs as usize).saturating_sub(reuse.available((si, kind, pi)));
        for n in 0..need {
            let job = Job { skill: si, kind, prompt: pi };
            if n == 0 {
                first.push(job);
            } else {
                repeats.push(job);
            }
        }
    }
    let warm = if first.is_empty() { Vec::new() } else { vec![first.remove(0)] };
    (warm, first, repeats)
}

fn prompt_text(plan: &TriggerPlan, skill: usize, kind: PromptKind, prompt: usize) -> &str {
    let p = &plan.skills[skill].1;
    match kind {
        PromptKind::Should => &p.should[prompt],
        PromptKind::ShouldNot => &p.should_not[prompt],
    }
}

/// Workspace slots: one deterministic directory per (skill, worker), created on first use
/// and kept until the end of [`execute`]. A worker owns its slot index, so no two
/// concurrent runs share a directory.
struct Slots<'a> {
    plan: &'a TriggerPlan,
    siblings: &'a [TriggerSkill],
    dirs: Mutex<HashMap<(usize, usize), SlotDir>>,
}

impl Slots<'_> {
    /// The workspace of `skill` for worker `slot`, installed on first use.
    fn get(&self, skill: usize, slot: usize) -> anyhow::Result<PathBuf> {
        let mut dirs = self.dirs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = dirs.get(&(skill, slot)) {
            return Ok(d.path().to_path_buf());
        }
        let s = &self.plan.skills[skill].0;
        let name = format!("aptitude-trigger-{}-{slot}", slot_hash(s));
        let dir = SlotDir::acquire(&name)?;
        install_skills(dir.path(), s, self.siblings)?;
        let path = dir.path().to_path_buf();
        dirs.insert((skill, slot), dir);
        Ok(path)
    }
}

/// 8-hex hash of a skill's directory path: the stable part of its slot names.
fn slot_hash(skill: &TriggerSkill) -> String {
    crate::ledger::content_hash(&[&skill.dir.to_string_lossy()], &[])
}

/// Execute every run in the plan, up to `opts.parallel` at a time, and build the report.
/// `on_done(finished, total)` is called after each new run (reused runs are not counted).
pub fn execute(
    plan: &TriggerPlan,
    opts: &TriggerRunOptions,
    on_done: &(dyn Fn(usize, usize) + Sync),
) -> anyhow::Result<TriggerReport> {
    let reuse = Reuse::find(plan, opts);
    let (warm, first, repeats) = phases(plan, &reuse);
    let first_new = warm.len() + first.len() + repeats.len();
    let ledger = LedgerCtx::new(plan, opts, if opts.ledger.is_some() { prompt_keys(plan, opts) } else { HashMap::new() });

    let mut results = reused_results(plan, &reuse, 0, plan.runs as usize);
    let harness = AgentHarness::new();
    let slots = Slots { plan, siblings: &opts.siblings, dirs: Mutex::new(HashMap::new()) };
    if first_new > 0 {
        let agent = harness.get_agent(AgentType::Claude).context("claude agent not registered")?;
        if !agent.is_available() {
            bail!("`claude` is not available on this system");
        }
        let mut done = 0;
        for phase in [&warm, &first, &repeats] {
            let r = run_jobs(&harness, &slots, plan, phase, opts, ledger.as_ref(), done, first_new, on_done);
            done += r.len();
            results.extend(r);
        }
    }

    // Confirmation pass: rerun every prompt that disagreed with its expectation, so a
    // single miss is not reported as a property of the prompt. Older ledger runs of the
    // prompt are reused first.
    let (confirm, skipped, confirm_reused) =
        confirm_jobs_with(plan, &results, opts.confirm_runs, opts.max_runs, first_new, &reuse);
    results.extend(confirm_reused);
    if !confirm.is_empty() {
        let agent = harness.get_agent(AgentType::Claude).context("claude agent not registered")?;
        if !agent.is_available() {
            bail!("`claude` is not available on this system");
        }
        let total = first_new + confirm.len();
        results.extend(run_jobs(&harness, &slots, plan, &confirm, opts, ledger.as_ref(), first_new, total, on_done));
    }
    drop(slots);
    let mut report = build_report(plan, &results, opts);
    report.confirm_skipped = skipped;
    Ok(report)
}

/// Reused results for each prompt: its ledger records `skip..skip + take`.
fn reused_results(plan: &TriggerPlan, reuse: &Reuse, skip: usize, take: usize) -> Vec<RunResult> {
    let mut out = Vec::new();
    for id in prompt_ids(plan) {
        if let Some(recs) = reuse.by_prompt.get(&id) {
            let name = &plan.skills[id.0].0.name;
            out.extend(recs.iter().skip(skip).take(take).map(|r| RunResult::from_record(id, name, r)));
        }
    }
    out
}

/// Run `jobs` up to `opts.parallel` at a time; worker `w` runs in slot `w`. `on_done` gets
/// `(offset + finished, total)`.
#[allow(clippy::too_many_arguments)]
fn run_jobs(
    harness: &AgentHarness,
    slots: &Slots<'_>,
    plan: &TriggerPlan,
    jobs: &[Job],
    opts: &TriggerRunOptions,
    ledger: Option<&LedgerCtx<'_>>,
    offset: usize,
    total: usize,
    on_done: &(dyn Fn(usize, usize) + Sync),
) -> Vec<RunResult> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(offset);
    let results: Mutex<Vec<Option<RunResult>>> = Mutex::new(vec![None; jobs.len()]);
    let workers = match opts.parallel {
        0 => MAX_PARALLEL,
        n => n,
    }
    .min(jobs.len());

    std::thread::scope(|scope| {
        for slot in 0..workers {
            let (next, done, results) = (&next, &done, &results);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(job) = jobs.get(i) else { break };
                let (skill, _) = &plan.skills[job.skill];
                let prompt = prompt_text(plan, job.skill, job.kind, job.prompt);
                let out = slots
                    .get(job.skill, slot)
                    .and_then(|ws| run_once(harness, &ws, skill, prompt, opts));
                if let (Some(l), Ok(o)) = (ledger, &out) {
                    l.record(plan, job, o, opts.model.clone());
                }
                let (outcome, usage, model_id) = match out {
                    Ok(o) => (Ok(o.evidence), o.usage, o.model_id),
                    Err(e) => (Err(format!("{e:#}")), Usage::default(), None),
                };
                results.lock().unwrap()[i] = Some(RunResult {
                    skill: job.skill,
                    kind: job.kind,
                    prompt: job.prompt,
                    outcome,
                    usage,
                    model_id,
                    reused: false,
                });
                on_done(done.fetch_add(1, Ordering::SeqCst) + 1, total);
            });
        }
    });

    results.into_inner().unwrap().into_iter().flatten().collect()
}

/// [`confirm_jobs_with`] without ledger reuse, the whole cap left for confirmation.
#[cfg(test)]
fn confirm_jobs(plan: &TriggerPlan, first: &[RunResult], confirm_runs: u32, max_runs: u32) -> (Vec<Job>, u32) {
    let (jobs, skipped, _) = confirm_jobs_with(plan, first, confirm_runs, max_runs, first.len(), &Reuse::default());
    (jobs, skipped)
}

/// The confirmation runs: `confirm_runs` more runs of every prompt whose first-pass runs
/// disagreed with its expectation (a should prompt that missed, a should-not prompt that
/// triggered). Older ledger runs of the prompt (past the first `plan.runs`) are reused
/// first. With `max_runs` > 0, prompts whose new runs would exceed it (counting the
/// `first_new` runs of the first pass) are skipped. Returns the jobs, the number of prompts
/// skipped and the reused results.
fn confirm_jobs_with(
    plan: &TriggerPlan,
    first: &[RunResult],
    confirm_runs: u32,
    max_runs: u32,
    first_new: usize,
    reuse: &Reuse,
) -> (Vec<Job>, u32, Vec<RunResult>) {
    if confirm_runs == 0 {
        return (Vec::new(), 0, Vec::new());
    }
    let mut budget = match max_runs {
        0 => u64::MAX,
        n => (n as u64).saturating_sub(first_new as u64),
    };
    let mut out = Vec::new();
    let mut reused = Vec::new();
    let mut skipped = 0;
    for (si, kind, pi) in prompt_ids(plan) {
        let disagreed = first.iter().any(|r| {
            r.skill == si
                && r.kind == kind
                && r.prompt == pi
                && r.outcome.as_ref().is_ok_and(|ev| ev.triggered != (kind == PromptKind::Should))
        });
        if !disagreed {
            continue;
        }
        let name = &plan.skills[si].0.name;
        let old: Vec<RunResult> = reuse
            .by_prompt
            .get(&(si, kind, pi))
            .into_iter()
            .flatten()
            .skip(plan.runs as usize)
            .take(confirm_runs as usize)
            .map(|r| RunResult::from_record((si, kind, pi), name, r))
            .collect();
        let need = confirm_runs as u64 - old.len() as u64;
        if budget < need {
            skipped += 1;
            continue;
        }
        budget -= need;
        reused.extend(old);
        for _ in 0..need {
            out.push(Job { skill: si, kind, prompt: pi });
        }
    }
    (out, skipped, reused)
}

/// One agent run in the workspace `ws` (the skill and its siblings already installed).
fn run_once(
    harness: &AgentHarness,
    ws: &Path,
    skill: &TriggerSkill,
    prompt: &str,
    opts: &TriggerRunOptions,
) -> anyhow::Result<RunOutput> {
    let options = AgentOptions {
        disallowed_tools: DISALLOWED_TOOLS.iter().map(|s| s.to_string()).collect(),
        model: opts.model.clone(),
        extra_args: vec![
            "--setting-sources".into(),
            "project".into(),
            "--max-turns".into(),
            opts.max_turns.max(1).to_string(),
        ],
        isolate_mcp: !opts.allow_mcp,
        ..Default::default()
    };
    let config = ExecutionConfig::new()
        .with_working_dir(ws.to_path_buf())
        .with_options(options)
        .with_env(opts.env.iter().cloned());
    // A max-turns stop exits 1 but still writes the log; the adapter only fails when the
    // log is missing.
    let (raw, trace) = harness.execute_trace(Some(AgentType::Claude), prompt, config)?;
    let calls = trace.tool_calls()?;
    let log_path = raw.session_log_path.context("run produced no session log")?;
    let evidence = evidence(&calls, &trace, &skill.name, raw.exit_code)?;
    Ok(RunOutput {
        evidence,
        usage: trace.usage(),
        model_id: trace.model_id().map(str::to_string),
        session_log: Some(log_path),
        facts: Some(RunFacts::from_trace(&trace, &calls)),
    })
}

/// A run's evidence from its decoded session, or an error when the agent failed: a
/// non-zero exit code is a normal stop only with a `max_turns_reached` attachment in the log
/// (FACTS section 1); anything else is an error (excluded from rates), never "not
/// triggered".
pub fn evidence(
    calls: &[crate::parser::ToolCall],
    trace: &crate::trace::Trace,
    name: &str,
    exit_code: Option<i32>,
) -> anyhow::Result<RunEvidence> {
    let ev = analyze_trace(calls, trace, name);
    match exit_code {
        Some(code) if code != 0 && !ev.max_turns_reached => {
            bail!("agent exited with code {code} without reaching max turns")
        }
        _ => Ok(ev),
    }
}

/// Copy `skill` (and `siblings`, minus itself) to `<ws>/.claude/skills/<name>/`.
pub fn install_skills(ws: &Path, skill: &TriggerSkill, siblings: &[TriggerSkill]) -> anyhow::Result<()> {
    let base = ws.join(".claude").join("skills");
    copy_skill(&skill.dir, &base.join(&skill.name))?;
    for s in siblings {
        if s.name != skill.name && !base.join(&s.name).exists() {
            copy_skill(&s.dir, &base.join(&s.name))?;
        }
    }
    Ok(())
}

/// Copy a skill directory, following symlinks, without `.git`.
fn copy_skill(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let walker = walkdir::WalkDir::new(src)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git");
    for entry in walker {
        let entry = entry.with_context(|| format!("Failed to walk {}", src.display()))?;
        let rel = entry.path().strip_prefix(src).unwrap_or(entry.path());
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else {
            std::fs::copy(entry.path(), &target)
                .with_context(|| format!("Failed to copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Aggregate run results into a report (in plan order, independent of completion order).
/// Per prompt, the first `plan.runs` results are the first pass (reused ones first, as
/// [`execute`] collects them) and the rest are confirmation runs.
pub fn build_report(plan: &TriggerPlan, results: &[RunResult], opts: &TriggerRunOptions) -> TriggerReport {
    let mut skills = Vec::new();
    for (si, (skill, prompts)) in plan.skills.iter().enumerate() {
        let mut listed: Vec<String> = Vec::new();
        let mut tokens = 0;
        let mut usage = Usage::default();
        let mut model_id: Option<String> = None;
        let mut reused = 0;
        let mut max_turns = 0;
        let mut reports = Vec::new();
        for (kind, list) in [(PromptKind::Should, &prompts.should), (PromptKind::ShouldNot, &prompts.should_not)] {
            for (pi, text) in list.iter().enumerate() {
                let mut pr = PromptReport {
                    kind,
                    prompt: text.clone(),
                    rate: Rate::default(),
                    errors: 0,
                    error: None,
                    competitors: BTreeMap::new(),
                    confirm_runs: 0,
                };
                let mut n = 0u32;
                for r in results.iter().filter(|r| r.skill == si && r.kind == kind && r.prompt == pi) {
                    // Runs past the first `plan.runs` of a prompt are confirmation runs.
                    n += 1;
                    if n > plan.runs {
                        pr.confirm_runs += 1;
                    }
                    reused += r.reused as u32;
                    if !r.reused {
                        usage.add(&r.usage);
                        if model_id.is_none() {
                            model_id = r.model_id.clone();
                        }
                    }
                    match &r.outcome {
                        Ok(ev) => {
                            pr.rate.runs += 1;
                            pr.rate.triggered += ev.triggered as u32;
                            if !r.reused {
                                tokens += ev.tokens;
                            }
                            max_turns += ev.max_turns_reached as u32;
                            let mut seen: Vec<&str> = ev.competitors(&skill.name).collect();
                            seen.sort();
                            seen.dedup();
                            for c in seen {
                                *pr.competitors.entry(c.to_string()).or_default() += 1;
                            }
                            for n in &ev.listed {
                                if !listed.contains(n) {
                                    listed.push(n.clone());
                                }
                            }
                        }
                        Err(e) => {
                            pr.errors += 1;
                            pr.error.get_or_insert_with(|| e.clone());
                        }
                    }
                }
                reports.push(pr);
            }
        }
        let mut s = SkillReport {
            name: skill.name.clone(),
            skill_md: skill.skill_md.clone(),
            description_line: skill.description_line,
            should: Rate::default(),
            should_not: Rate::default(),
            prompts: reports,
            tokens,
            usage,
            model_id,
            reused,
            builtins_listed: builtins_in(&listed),
            listed,
            max_turns_reached: max_turns,
        };
        s.recompute_totals();
        skills.push(s);
    }
    let mut usage = Usage::default();
    for s in &skills {
        usage.add(&s.usage);
    }
    TriggerReport {
        runs_per_prompt: plan.runs,
        confirm_runs: opts.confirm_runs,
        confirm_skipped: 0,
        model: opts.model.clone(),
        with_siblings: !opts.siblings.is_empty(),
        tokens: skills.iter().map(|s| s.tokens).sum(),
        model_id: skills.iter().find_map(|s| s.model_id.clone()),
        usage,
        reused: skills.iter().map(|s| s.reused).sum(),
        skills,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn skill(name: &str, dir: PathBuf) -> TriggerSkill {
        TriggerSkill {
            name: name.into(),
            dir,
            skill_md: format!(".claude/skills/{name}/SKILL.md").into(),
            description: String::new(),
            description_line: 3,
            body: String::new(),
        }
    }

    fn plan(n_should: usize, n_not: usize, runs: u32, skills: usize) -> TriggerPlan {
        let p = TriggerPrompts {
            should: (0..n_should).map(|i| format!("s{i}")).collect(),
            should_not: (0..n_not).map(|i| format!("n{i}")).collect(),
        };
        TriggerPlan {
            skills: (0..skills).map(|i| (skill(&format!("k{i}"), PathBuf::new()), p.clone())).collect(),
            runs,
        }
    }

    #[test]
    fn budget_and_description() {
        let p = plan(8, 8, 3, 1);
        assert_eq!(p.total_runs(), 48);
        assert_eq!(p.describe(), "Running 48 runs (16 prompts × 3) for k0…");
        assert!(p.check_budget(60).is_ok());
        assert!(p.check_budget(48).is_ok());
        let two = plan(8, 8, 3, 2);
        assert_eq!(two.total_runs(), 96);
        let err = two.check_budget(60).unwrap_err().to_string();
        assert!(err.contains("96") && err.contains("60") && err.contains("trigger.max_runs"), "{err}");
        assert_eq!(jobs(&two).len(), 96);
    }

    #[test]
    fn report_aggregates_in_plan_order() {
        let p = plan(2, 1, 2, 1);
        let ev = |triggered: bool, other: Option<&str>| RunEvidence {
            triggered,
            skills_invoked: other.map(|o| vec![o.to_string()]).unwrap_or_default(),
            listed: vec!["k0".into(), "dataviz".into()],
            tokens: 10,
            max_turns_reached: false,
        };
        let r = |kind, prompt, outcome| RunResult { skill: 0, kind, prompt, outcome, usage: Usage::default(), model_id: None, reused: false };
        // Completion order is shuffled on purpose.
        let results = vec![
            r(PromptKind::ShouldNot, 0, Ok(ev(true, None))),
            r(PromptKind::Should, 1, Ok(ev(false, Some("rival")))),
            r(PromptKind::Should, 0, Ok(ev(true, None))),
            r(PromptKind::Should, 1, Err("boom".into())),
            r(PromptKind::Should, 0, Ok(ev(true, None))),
            r(PromptKind::ShouldNot, 0, Ok(ev(false, None))),
        ];
        let rep = build_report(&p, &results, &TriggerRunOptions::default());
        let s = &rep.skills[0];
        assert_eq!(s.should, Rate { triggered: 2, runs: 3 });
        assert_eq!(s.should_not, Rate { triggered: 1, runs: 2 });
        assert_eq!(s.prompts[0].prompt, "s0");
        assert_eq!(s.prompts[1].errors, 1);
        assert_eq!(s.prompts[1].error.as_deref(), Some("boom"));
        assert_eq!(s.prompts[1].competitors.get("rival"), Some(&1));
        assert_eq!(s.prompts[2].kind, PromptKind::ShouldNot);
        assert_eq!(s.tokens, 50);
        assert_eq!(rep.tokens, 50);
        assert!(s.was_listed());
        assert_eq!(s.builtins_listed, vec!["dataviz"]);
    }

    #[test]
    fn confirmation_reruns_only_disagreeing_prompts() {
        let p = plan(2, 2, 3, 1);
        let ev = |triggered: bool| Ok(RunEvidence { triggered, ..RunEvidence::default() });
        let r = |kind, prompt, outcome| RunResult { skill: 0, kind, prompt, outcome, usage: Usage::default(), model_id: None, reused: false };
        let mut first = Vec::new();
        for _ in 0..3 {
            first.push(r(PromptKind::Should, 0, ev(true)));
            first.push(r(PromptKind::ShouldNot, 0, ev(false)));
            first.push(r(PromptKind::ShouldNot, 1, ev(false)));
        }
        // s1: one miss in three; n1 triggered once; an errored run is not a disagreement.
        first.push(r(PromptKind::Should, 1, ev(true)));
        first.push(r(PromptKind::Should, 1, ev(true)));
        first.push(r(PromptKind::Should, 1, ev(false)));
        first[2] = r(PromptKind::ShouldNot, 1, ev(true));
        first[0] = r(PromptKind::Should, 0, Err("boom".into()));

        let (jobs, skipped) = confirm_jobs(&p, &first, 2, 0);
        let keys: Vec<(PromptKind, usize)> = jobs.iter().map(|j| (j.kind, j.prompt)).collect();
        assert_eq!(
            keys,
            [(PromptKind::Should, 1), (PromptKind::Should, 1), (PromptKind::ShouldNot, 1), (PromptKind::ShouldNot, 1)]
        );
        assert_eq!(skipped, 0);
        assert!(confirm_jobs(&p, &first, 0, 0).0.is_empty(), "0 disables");
        // Cap: 12 first-pass runs, cap 14 leaves room for one prompt's 2 reruns.
        let (jobs, skipped) = confirm_jobs(&p, &first, 2, 14);
        assert_eq!((jobs.len(), skipped), (2, 1));

        // The reruns confirm s1 (missed again twice: 2/5, a majority miss) and clear n1.
        let mut all = first.clone();
        all.push(r(PromptKind::Should, 1, ev(false)));
        all.push(r(PromptKind::Should, 1, ev(false)));
        all.push(r(PromptKind::ShouldNot, 1, ev(false)));
        all.push(r(PromptKind::ShouldNot, 1, ev(false)));
        let opts = TriggerRunOptions { confirm_runs: 2, ..Default::default() };
        let rep = build_report(&p, &all, &opts);
        let s = &rep.skills[0];
        let s1 = &s.prompts[1];
        assert_eq!((s1.rate, s1.confirm_runs), (Rate { triggered: 2, runs: 5 }, 2));
        assert!(s1.confirmed_miss());
        let n1 = &s.prompts[3];
        assert_eq!((n1.rate, n1.confirm_runs), (Rate { triggered: 1, runs: 5 }, 2));
        assert!(n1.misbehaved() && !n1.confirmed_miss());
        assert_eq!(s.prompts[0].confirm_runs, 0, "errors count as runs of the first pass");
        assert_eq!(s.confirmed_misses(PromptKind::Should), 1);
        assert_eq!(s.confirmed_misses(PromptKind::ShouldNot), 0);
    }

    /// A subagent's own skill listing and max-turns stop are not the main agent's: the
    /// trigger evidence reads the main log's only.
    #[test]
    fn subagent_listing_and_max_turns_are_ignored() {
        use serde_json::json;
        let d = tempfile::tempdir().unwrap();
        let main = d.path().join("s1.jsonl");
        let listing = |names: &[&str]| json!({"type":"attachment","attachment":{"type":"skill_listing","names":names}});
        let lines = [
            json!({"type":"user","cwd":"/w","message":{"role":"user","content":"greet"}}),
            listing(&["k0"]),
            json!({"type":"assistant","cwd":"/w","message":{"id":"m1","model":"claude-sonnet-5-5","role":"assistant",
                "content":[{"type":"tool_use","id":"t1","name":"Agent","input":{"prompt":"x"}}]}}),
            json!({"type":"user","cwd":"/w","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"done"}]}}),
        ];
        let text = |ls: &[serde_json::Value]| ls.iter().map(|l| l.to_string() + "\n").collect::<String>();
        std::fs::write(&main, text(&lines)).unwrap();
        let sub = d.path().join("s1/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let sub_lines = [
            json!({"type":"user","isSidechain":true,"message":{"role":"user","content":"x"}}),
            listing(&["other-skill"]),
            json!({"type":"attachment","attachment":{"type":"max_turns_reached","maxTurns":1,"turnCount":2}}),
        ];
        std::fs::write(sub.join("agent-a1.jsonl"), text(&sub_lines)).unwrap();

        let trace = crate::trace::read_claude(&main, std::time::Duration::ZERO).unwrap();
        assert!(trace.events.iter().any(|e| matches!(e, crate::trace::Event::MaxTurns { file: 1 })), "the subagent log was decoded");
        let calls = trace.tool_calls().unwrap();
        let ev = evidence(&calls, &trace, "k0", Some(0)).unwrap();
        assert_eq!(ev.listed, ["k0"]);
        assert!(!ev.max_turns_reached);
        // The subagent's max-turns stop does not make the main agent's exit 1 a normal stop.
        assert!(evidence(&calls, &trace, "k0", Some(1)).is_err());
    }

    #[test]
    fn nonzero_exit_without_max_turns_is_an_error() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-2.1.332/skills");
        let load = |f: &str| {
            let p = fx.join(f);
            let trace = crate::trace::read_claude(&p, std::time::Duration::ZERO).unwrap();
            (trace.tool_calls().unwrap(), trace)
        };
        let (calls, log) = load("invoke.jsonl");
        assert!(evidence(&calls, &log, "demo-greeter", Some(0)).unwrap().triggered);
        assert!(evidence(&calls, &log, "demo-greeter", None).is_ok());
        let err = evidence(&calls, &log, "demo-greeter", Some(1)).unwrap_err().to_string();
        assert!(err.contains("exited with code 1"), "{err}");
        // A crashed run that never got to the skill is an error too, not "not triggered".
        assert!(evidence(&[], &crate::trace::Trace::default(), "demo-greeter", Some(137)).is_err());

        // Exit 1 with the max-turns attachment is a normal stop.
        let (calls, log) = load("invoke-max-turns.jsonl");
        let ev = evidence(&calls, &log, "demo-greeter", Some(1)).unwrap();
        assert!(ev.max_turns_reached && ev.triggered);

        // In the report, the failed run counts as an error and stays out of the rate.
        let p = plan(1, 0, 2, 1);
        let results = vec![
            RunResult { skill: 0, kind: PromptKind::Should, prompt: 0, outcome: Ok(RunEvidence::default()), usage: Usage::default(), model_id: None, reused: false },
            RunResult {
                skill: 0,
                kind: PromptKind::Should,
                prompt: 0,
                outcome: evidence(&[], &crate::trace::Trace::default(), "k0", Some(1)).map_err(|e| e.to_string()),
                usage: Usage::default(),
                model_id: None,
                reused: false,
            },
        ];
        let rep = build_report(&p, &results, &TriggerRunOptions::default());
        assert_eq!(rep.skills[0].should, Rate { triggered: 0, runs: 1 });
        assert_eq!(rep.skills[0].prompts[0].errors, 1);
    }

    #[test]
    fn installs_skill_and_siblings() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let all = super::super::skills::find_skills(&root).unwrap();
        let greeter = all.iter().find(|s| s.name == "greeter").unwrap();
        let ws = tempfile::tempdir().unwrap();
        install_skills(ws.path(), greeter, &all).unwrap();
        let base = ws.path().join(".claude/skills");
        assert!(base.join("greeter/SKILL.md").is_file());
        assert!(base.join("dir-named/SKILL.md").is_file() && !base.join("greeter/tests").exists());
        assert!(base.join("dir-named/SKILL.md").is_file());
    }

    /// Live: 2 should + 2 should-not prompts × 1 run of the `skill-trigger` example skill.
    #[test]
    #[ignore = "runs claude"]
    fn live_pg_migration_review_trigger() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/skill-trigger/fixture");
        let skill = super::super::skills::load_skill(
            &root.join(".claude/skills/pg-migration-review"),
            &root,
        )
        .unwrap();
        assert_eq!(skill.name, "pg-migration-review");
        let prompts = TriggerPrompts {
            should: vec![
                "Is this migration safe to run against prod? ALTER TABLE orders ADD COLUMN status text NOT NULL DEFAULT 'new';".into(),
                "Review my Postgres migration for locking problems before I ship it: CREATE INDEX orders_status_idx ON orders(status);".into(),
            ],
            should_not: vec![
                "Write a SQL query that counts orders per status.".into(),
                "What's the difference between a Postgres view and a materialized view?".into(),
            ],
        };
        let plan = TriggerPlan { skills: vec![(skill, prompts)], runs: 1 };
        let opts = TriggerRunOptions { max_turns: 3, model: Some("haiku".into()), ..Default::default() };
        let report = execute(&plan, &opts, &|_, _| {}).unwrap();
        eprintln!("{}", crate::trigger::render_text(&report, &Default::default()));
        let s = &report.skills[0];
        assert_eq!(s.errors(), 0, "{:?}", s.prompts);
        assert_eq!(s.should.runs + s.should_not.runs, 4);
        assert!(s.was_listed(), "skill not listed: {:?}", s.listed);
        assert!(s.should.triggered >= 1, "{s:?}");
        assert!(report.tokens > 0);
    }

    #[test]
    fn ledger_records_trigger_runs() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let dir = root.join("skills/k0");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: k0\n---\n").unwrap();
        let p = TriggerPlan { skills: vec![(skill("k0", dir), TriggerPrompts { should: vec!["s".into()], should_not: vec!["n".into()] })], runs: 1 };
        let opts = TriggerRunOptions {
            model: Some("haiku".into()),
            ledger: Some(crate::ledger::LedgerTarget { root: root.clone(), source: "trigger".into() }),
            ..Default::default()
        };
        let keys = prompt_keys(&p, &opts);
        let ctx = LedgerCtx::new(&p, &opts, keys.clone()).unwrap();
        let ev = RunEvidence { triggered: true, skills_invoked: vec!["k0".into()], tokens: 7, ..Default::default() };
        let usage = Usage { input: 3, output: 4, ..Default::default() };
        let out = RunOutput { evidence: ev, usage, model_id: None, session_log: None, facts: None };
        ctx.record(&p, &Job { skill: 0, kind: PromptKind::ShouldNot, prompt: 0 }, &out, opts.model.clone());
        let recs = crate::ledger::read(&root);
        assert_eq!(recs.len(), 1);
        let r = &recs[0];
        assert_eq!(r.arm, crate::ledger::Arm::Trigger { skill: "k0".into(), expect: "should_not".into() });
        assert!(!r.passed, "triggered on a should-not prompt");
        assert_eq!((r.skill_invoked, r.tokens, r.source.as_str()), (Some(true), None, "trigger"));
        assert_eq!(r.test_path, PathBuf::from("skills/k0/SKILL.md"));
        assert_eq!(r.steering_hash, keys[&(0, PromptKind::ShouldNot, 0)]);
        assert_eq!(r.usage, Some(usage));
        // No ledger target: nothing recorded.
        assert!(LedgerCtx::new(&p, &TriggerRunOptions::default(), HashMap::new()).is_none());

        // Reuse: the record covers (0, ShouldNot, 0) only, and only with reuse on.
        let reuse = Reuse::find(&p, &TriggerRunOptions { reuse: true, ..opts.clone() });
        assert_eq!(reuse.available((0, PromptKind::ShouldNot, 0)), 1);
        assert_eq!(reuse.available((0, PromptKind::Should, 0)), 0);
        assert_eq!(reuse.reused_runs(&p), 1);
        assert_eq!(Reuse::find(&p, &opts).reused_runs(&p), 0, "reuse off");
        let d = p.describe_with(&reuse);
        assert!(d.starts_with("Running 1 runs (2 prompts × 1; 1 reused from the ledger)"), "{d}");
        let (warm, first, repeats) = phases(&p, &reuse);
        assert_eq!((warm.len(), first.len(), repeats.len()), (1, 0, 0));
        assert_eq!(warm[0].kind, PromptKind::Should);
        // The reused run reports its ledger evidence; its log is gone, so it counts as listed.
        let rr = reused_results(&p, &reuse, 0, 1);
        assert!(rr[0].reused && rr[0].outcome.as_ref().unwrap().triggered);
        let rep = build_report(&p, &rr, &opts);
        assert_eq!((rep.reused, rep.usage, rep.skills[0].should_not), (1, Usage::default(), Rate { triggered: 1, runs: 1 }));
        assert!(rep.skills[0].was_listed());
    }

    #[test]
    fn prompt_keys_follow_what_the_agent_sees() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("k0");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: k0\n---\nbody").unwrap();
        let mut sib = skill("sib", d.path().join("sib"));
        sib.description = "Use for sib.".into();
        sib.body = "one".into();
        let p = TriggerPlan {
            skills: vec![(
                skill("k0", dir.clone()),
                TriggerPrompts { should: vec!["a".into(), "b".into()], should_not: vec!["a".into()] },
            )],
            runs: 1,
        };
        let opts = TriggerRunOptions { siblings: vec![sib.clone()], ..Default::default() };
        let k = prompt_keys(&p, &opts);
        let a = k[&(0, PromptKind::Should, 0)].clone();
        assert_ne!(a, k[&(0, PromptKind::Should, 1)], "prompt text");
        assert_ne!(a, k[&(0, PromptKind::ShouldNot, 0)], "expectation");
        // A sibling's body is not listed, so it does not change the key; its description does.
        sib.body = "two".into();
        let with = |s: &TriggerSkill| TriggerRunOptions { siblings: vec![s.clone()], ..Default::default() };
        assert_eq!(prompt_keys(&p, &with(&sib))[&(0, PromptKind::Should, 0)], a);
        sib.description = "Use for other things.".into();
        assert_ne!(prompt_keys(&p, &with(&sib))[&(0, PromptKind::Should, 0)], a);
        let m = TriggerRunOptions { model: Some("haiku".into()), ..opts.clone() };
        assert_ne!(prompt_keys(&p, &m)[&(0, PromptKind::Should, 0)], a, "model");
        std::fs::write(dir.join("SKILL.md"), "---\nname: k0\n---\nedited").unwrap();
        assert_ne!(prompt_keys(&p, &opts)[&(0, PromptKind::Should, 0)], a, "skill content");
    }

    fn trigger_rec(expect: &str, invoked: bool) -> RunRecord {
        RunRecord {
            v: crate::ledger::VERSION,
            ts: 0,
            source: "run".into(),
            test_path: "t".into(),
            test_name: "k0".into(),
            arm: crate::ledger::Arm::Trigger { skill: "k0".into(), expect: expect.into() },
            steering_hash: "key".into(),
            model: None,
            session_log: None,
            passed: invoked,
            assertions: vec![],
            skill_invoked: Some(invoked),
            skills_invoked: vec![],
            tokens: Some(1),
            usage: None,
            input_hash: None,
            inputs: None,
            facts: None,
        }
    }

    #[test]
    fn phases_warm_up_then_first_runs_then_repeats() {
        let p = plan(2, 1, 3, 1);
        let (warm, first, repeats) = phases(&p, &Reuse::default());
        let ids = |v: &[Job]| v.iter().map(|j| (j.kind, j.prompt)).collect::<Vec<_>>();
        assert_eq!(ids(&warm), [(PromptKind::Should, 0)]);
        assert_eq!(ids(&first), [(PromptKind::Should, 1), (PromptKind::ShouldNot, 0)]);
        assert_eq!(repeats.len(), 6);
        // Two ledger runs of s0; the should-not record has another key.
        let keys = HashMap::from([
            ((0, PromptKind::Should, 0), "key".to_string()),
            ((0, PromptKind::ShouldNot, 0), "other".to_string()),
        ]);
        let recs = [trigger_rec("should", true), trigger_rec("should", true), trigger_rec("should_not", false)];
        let reuse = Reuse::from_records(&p, &keys, &recs);
        assert_eq!(reuse.reused_runs(&p), 2);
        let (warm, first, repeats) = phases(&p, &reuse);
        assert_eq!(warm.len() + first.len() + repeats.len(), 7);
        assert!(p.check_budget_with(7, &reuse).is_ok() && p.check_budget_with(6, &reuse).is_err());
    }

    #[test]
    fn confirmation_reuses_older_ledger_runs_first() {
        let p = plan(1, 0, 1, 1);
        let keys = HashMap::from([((0, PromptKind::Should, 0), "key".to_string())]);
        // Newest first: the miss (appended last) is the first-pass run.
        let reuse = Reuse::from_records(&p, &keys, &[trigger_rec("should", true), trigger_rec("should", false)]);
        let first = reused_results(&p, &reuse, 0, 1);
        assert!(!first[0].outcome.as_ref().unwrap().triggered);
        let (jobs, skipped, old) = confirm_jobs_with(&p, &first, 2, 0, 0, &reuse);
        assert_eq!((jobs.len(), skipped, old.len()), (1, 0, 1));
        assert!(old[0].reused && old[0].outcome.as_ref().unwrap().triggered);
        // No new runs left under the cap: the prompt is skipped and nothing is reused.
        let (jobs, skipped, old) = confirm_jobs_with(&p, &first, 2, 1, 1, &reuse);
        assert_eq!((jobs.len(), skipped, old.len()), (0, 1, 0));
    }

    #[test]
    fn slots_install_once_and_differ_per_worker() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let all = super::super::skills::find_skills(&root).unwrap();
        let greeter = all.iter().find(|s| s.name == "greeter").unwrap().clone();
        let p = TriggerPlan { skills: vec![(greeter, TriggerPrompts::default())], runs: 1 };
        let slots = Slots { plan: &p, siblings: &all, dirs: Mutex::new(HashMap::new()) };
        let a = slots.get(0, 0).unwrap();
        assert!(a.join(".claude/skills/greeter/SKILL.md").is_file());
        assert_eq!(slots.get(0, 0).unwrap(), a, "reused within the run");
        let b = slots.get(0, 1).unwrap();
        assert_ne!(a, b);
        assert!(a.file_name().unwrap().to_string_lossy().starts_with("aptitude-trigger-"));
        drop(slots);
        assert!(!a.exists() && !b.exists(), "removed at the end of the run");
    }
}
