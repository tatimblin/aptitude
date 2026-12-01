//! Planning, budgeting and executing trigger runs.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context};

use super::detect::{analyze, builtins_in, RunEvidence};
use super::prompts::{TriggerPrompts, PROMPTS_FILE};
use super::report::{PromptKind, PromptReport, Rate, SkillReport, TriggerReport};
use super::skills::TriggerSkill;
use crate::agents::{AgentHarness, AgentOptions, AgentType, ExecutionConfig};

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

    /// Total agent runs: prompts × runs, over all skills.
    pub fn total_runs(&self) -> u64 {
        self.prompt_count() as u64 * self.runs as u64
    }

    /// One-line plan, e.g. `Running 48 runs (16 prompts × 3) for volo-sports…`.
    pub fn describe(&self) -> String {
        let names: Vec<&str> = self.skills.iter().map(|(s, _)| s.name.as_str()).collect();
        format!(
            "Running {} runs ({} prompts × {}) for {}…",
            self.total_runs(),
            self.prompt_count(),
            self.runs,
            names.join(", ")
        )
    }

    /// Refuse a plan over the spend cap.
    pub fn check_budget(&self, max_runs: u32) -> anyhow::Result<()> {
        let total = self.total_runs();
        if total > max_runs as u64 {
            bail!(
                "refusing to start {total} agent runs ({} prompts × {}): the cap is {max_runs}. \
                 Lower --runs, trim the prompts, or raise --max-runs / `trigger.max_runs` in \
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
    /// [`TriggerPlan::check_budget`]; confirmation runs past the cap are skipped.
    pub max_runs: u32,
    /// Append one [`crate::ledger::RunRecord`] per run here (`None`: no ledger).
    pub ledger: Option<crate::evidence::LedgerTarget>,
}

/// Per-skill ledger fields: the repo-relative prompts file and the steering hash.
struct LedgerCtx<'a> {
    target: &'a crate::evidence::LedgerTarget,
    skills: Vec<(std::path::PathBuf, String)>,
}

impl<'a> LedgerCtx<'a> {
    fn new(plan: &TriggerPlan, opts: &'a TriggerRunOptions) -> Option<Self> {
        let target = opts.ledger.as_ref()?;
        let root = &target.root;
        let loc = crate::lint::LintConfig::discover(root)
            .ok()
            .map(|(cfg, p)| super::PromptsLocation::from_config(p.as_deref(), root, &cfg.trigger.prompts));
        let skills = plan
            .skills
            .iter()
            .map(|(skill, _)| {
                let prompts = loc.as_ref().and_then(|l| l.existing(skill));
                let test_path = prompts
                    .as_deref()
                    .map(|p| crate::evidence::rel_to(root, p))
                    .unwrap_or_else(|| crate::evidence::rel_to(root, &skill.dir.join("SKILL.md")));
                let mut paths: Vec<&Path> = vec![skill.dir.as_path()];
                paths.extend(opts.siblings.iter().filter(|s| s.name != skill.name).map(|s| s.dir.as_path()));
                if let Some(p) = prompts.as_deref() {
                    paths.push(p);
                }
                let labels = format!("trigger:{:?}:{}:{}", opts.model, opts.max_turns, opts.siblings.len());
                (test_path, crate::evidence::content_hash(&[&labels], &paths))
            })
            .collect();
        Some(Self { target, skills })
    }

    fn record(&self, plan: &TriggerPlan, job: &Job, ev: &RunEvidence, session_log: Option<std::path::PathBuf>, model: Option<String>) {
        let (skill, _) = &plan.skills[job.skill];
        let (test_path, hash) = &self.skills[job.skill];
        let should = job.kind == PromptKind::Should;
        let record = crate::ledger::RunRecord {
            v: crate::ledger::VERSION,
            ts: crate::evidence::now_secs(),
            source: self.target.source.clone(),
            test_path: test_path.clone(),
            test_name: skill.name.clone(),
            arm: crate::ledger::Arm::Trigger {
                skill: skill.name.clone(),
                expect: if should { "should" } else { "should_not" }.into(),
            },
            steering_hash: hash.clone(),
            model,
            session_log,
            passed: ev.triggered == should,
            assertions: Vec::new(),
            skill_invoked: Some(ev.triggered),
            skills_invoked: ev.skills_invoked.clone(),
            tokens: Some(ev.tokens),
        };
        if let Some(w) = crate::evidence::append_record(&self.target.root, &record) {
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
}

#[derive(Debug, Clone)]
struct Job {
    skill: usize,
    kind: PromptKind,
    prompt: usize,
}

fn jobs(plan: &TriggerPlan) -> Vec<Job> {
    let mut out = Vec::new();
    for (si, (_, p)) in plan.skills.iter().enumerate() {
        for (kind, list) in [(PromptKind::Should, &p.should), (PromptKind::ShouldNot, &p.should_not)] {
            for pi in 0..list.len() {
                for _ in 0..plan.runs {
                    out.push(Job { skill: si, kind, prompt: pi });
                }
            }
        }
    }
    out
}

fn prompt_text(plan: &TriggerPlan, skill: usize, kind: PromptKind, prompt: usize) -> &str {
    let p = &plan.skills[skill].1;
    match kind {
        PromptKind::Should => &p.should[prompt],
        PromptKind::ShouldNot => &p.should_not[prompt],
    }
}

/// Execute every run in the plan, up to `opts.parallel` at a time, and build the report.
/// `on_done(finished, total)` is called after each run.
pub fn execute(
    plan: &TriggerPlan,
    opts: &TriggerRunOptions,
    on_done: &(dyn Fn(usize, usize) + Sync),
) -> anyhow::Result<TriggerReport> {
    let harness = AgentHarness::new();
    let agent = harness.get_agent(AgentType::Claude).context("claude agent not registered")?;
    if !agent.is_available() {
        bail!("`claude` is not available on this system");
    }

    let ledger = LedgerCtx::new(plan, opts);
    let first = jobs(plan);
    let mut results = run_jobs(&harness, plan, &first, opts, ledger.as_ref(), 0, first.len(), on_done);

    // Confirmation pass: rerun every prompt that disagreed with its expectation, so a
    // single miss is not reported as a property of the prompt.
    let (confirm, skipped) = confirm_jobs(plan, &results, opts.confirm_runs, opts.max_runs);
    if !confirm.is_empty() {
        let total = first.len() + confirm.len();
        results.extend(run_jobs(&harness, plan, &confirm, opts, ledger.as_ref(), first.len(), total, on_done));
    }
    let mut report = build_report(plan, &results, opts);
    report.confirm_skipped = skipped;
    Ok(report)
}

/// Run `jobs` up to `opts.parallel` at a time. `on_done` gets `(offset + finished, total)`.
#[allow(clippy::too_many_arguments)]
fn run_jobs(
    harness: &AgentHarness,
    plan: &TriggerPlan,
    jobs: &[Job],
    opts: &TriggerRunOptions,
    ledger: Option<&LedgerCtx<'_>>,
    offset: usize,
    total: usize,
    on_done: &(dyn Fn(usize, usize) + Sync),
) -> Vec<RunResult> {
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(offset);
    let results: Mutex<Vec<Option<RunResult>>> = Mutex::new(vec![None; jobs.len()]);
    let workers = match opts.parallel {
        0 => MAX_PARALLEL,
        n => n,
    }
    .min(jobs.len().max(1));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(job) = jobs.get(i) else { break };
                let (skill, _) = &plan.skills[job.skill];
                let prompt = prompt_text(plan, job.skill, job.kind, job.prompt);
                let outcome = run_once(harness, skill, prompt, opts).map(|(ev, log)| {
                    if let Some(l) = ledger {
                        l.record(plan, job, &ev, Some(log), opts.model.clone());
                    }
                    ev
                });
                let outcome = outcome.map_err(|e| format!("{e:#}"));
                results.lock().unwrap()[i] = Some(RunResult {
                    skill: job.skill,
                    kind: job.kind,
                    prompt: job.prompt,
                    outcome,
                });
                on_done(done.fetch_add(1, Ordering::SeqCst) + 1, total);
            });
        }
    });

    results.into_inner().unwrap().into_iter().flatten().collect()
}

/// The confirmation jobs: `confirm_runs` more runs of every prompt whose first-pass runs
/// disagreed with its expectation (a should prompt that missed, a should-not prompt that
/// triggered). With `max_runs` > 0, prompts that would exceed it (counting the first pass)
/// are skipped; returns the jobs and the number of prompts skipped.
fn confirm_jobs(plan: &TriggerPlan, first: &[RunResult], confirm_runs: u32, max_runs: u32) -> (Vec<Job>, u32) {
    if confirm_runs == 0 {
        return (Vec::new(), 0);
    }
    let mut budget = match max_runs {
        0 => u64::MAX,
        n => (n as u64).saturating_sub(first.len() as u64),
    };
    let mut out = Vec::new();
    let mut skipped = 0;
    for (si, (_, p)) in plan.skills.iter().enumerate() {
        for (kind, list) in [(PromptKind::Should, &p.should), (PromptKind::ShouldNot, &p.should_not)] {
            for pi in 0..list.len() {
                let disagreed = first.iter().any(|r| {
                    r.skill == si
                        && r.kind == kind
                        && r.prompt == pi
                        && r.outcome.as_ref().is_ok_and(|ev| ev.triggered != (kind == PromptKind::Should))
                });
                if !disagreed {
                    continue;
                }
                if budget < confirm_runs as u64 {
                    skipped += 1;
                    continue;
                }
                budget -= confirm_runs as u64;
                for _ in 0..confirm_runs {
                    out.push(Job { skill: si, kind, prompt: pi });
                }
            }
        }
    }
    (out, skipped)
}

/// One agent run in a fresh workspace.
fn run_once(
    harness: &AgentHarness,
    skill: &TriggerSkill,
    prompt: &str,
    opts: &TriggerRunOptions,
) -> anyhow::Result<(RunEvidence, std::path::PathBuf)> {
    // In $TMPDIR, never under Claude's own temp dir (CLAUDE.md does not load there).
    let ws = tempfile::Builder::new()
        .prefix("aptitude-trigger-")
        .tempdir()
        .context("Failed to create workspace")?;
    install_skills(ws.path(), skill, &opts.siblings)?;

    let options = AgentOptions {
        disallowed_tools: DISALLOWED_TOOLS.iter().map(|s| s.to_string()).collect(),
        model: opts.model.clone(),
        extra_args: vec![
            "--setting-sources".into(),
            "project".into(),
            "--max-turns".into(),
            opts.max_turns.to_string(),
        ],
        isolate_mcp: !opts.allow_mcp,
        ..Default::default()
    };
    let config = ExecutionConfig::new()
        .with_working_dir(ws.path().to_path_buf())
        .with_options(options);
    // A max-turns stop exits 1 but still writes the log; the adapter only fails when the
    // log is missing.
    let out = harness.execute(Some(AgentType::Claude), prompt, config)?;
    let log_path = out.session_log_path.context("run produced no session log")?;
    let log = std::fs::read_to_string(&log_path)
        .with_context(|| format!("Failed to read {}", log_path.display()))?;
    Ok((evidence(&out.result.tool_calls, &log, &skill.name, out.exit_code)?, log_path))
}

/// A run's evidence, or an error when the agent failed: a non-zero exit code is a normal
/// stop only with a `max_turns_reached` attachment in the log (FACTS section 1); anything
/// else is an error (excluded from rates), never "not triggered".
pub fn evidence(
    calls: &[crate::parser::ToolCall],
    log: &str,
    name: &str,
    exit_code: Option<i32>,
) -> anyhow::Result<RunEvidence> {
    let ev = analyze(calls, log, name);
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

/// Copy a skill directory, following symlinks, without `.git` or the prompts file.
fn copy_skill(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let walker = walkdir::WalkDir::new(src)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git");
    for entry in walker {
        let entry = entry.with_context(|| format!("Failed to walk {}", src.display()))?;
        let rel = entry.path().strip_prefix(src).unwrap_or(entry.path());
        if rel == Path::new(PROMPTS_FILE) {
            continue;
        }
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
pub fn build_report(plan: &TriggerPlan, results: &[RunResult], opts: &TriggerRunOptions) -> TriggerReport {
    let mut skills = Vec::new();
    for (si, (skill, prompts)) in plan.skills.iter().enumerate() {
        let mut listed: Vec<String> = Vec::new();
        let mut tokens = 0;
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
                    match &r.outcome {
                        Ok(ev) => {
                            pr.rate.runs += 1;
                            pr.rate.triggered += ev.triggered as u32;
                            tokens += ev.tokens;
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
            builtins_listed: builtins_in(&listed),
            listed,
            max_turns_reached: max_turns,
        };
        s.recompute_totals();
        skills.push(s);
    }
    TriggerReport {
        runs_per_prompt: plan.runs,
        confirm_runs: opts.confirm_runs,
        confirm_skipped: 0,
        model: opts.model.clone(),
        with_siblings: !opts.siblings.is_empty(),
        tokens: skills.iter().map(|s| s.tokens).sum(),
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
        assert!(err.contains("96") && err.contains("60") && err.contains("--max-runs"), "{err}");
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
        let r = |kind, prompt, outcome| RunResult { skill: 0, kind, prompt, outcome };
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
        let r = |kind, prompt, outcome| RunResult { skill: 0, kind, prompt, outcome };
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

    #[test]
    fn nonzero_exit_without_max_turns_is_an_error() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-2.1.332/skills");
        let load = |f: &str| {
            let p = fx.join(f);
            (crate::parser::parse_jsonl_file(&p).unwrap(), std::fs::read_to_string(&p).unwrap())
        };
        let (calls, log) = load("invoke.jsonl");
        assert!(evidence(&calls, &log, "demo-greeter", Some(0)).unwrap().triggered);
        assert!(evidence(&calls, &log, "demo-greeter", None).is_ok());
        let err = evidence(&calls, &log, "demo-greeter", Some(1)).unwrap_err().to_string();
        assert!(err.contains("exited with code 1"), "{err}");
        // A crashed run that never got to the skill is an error too, not "not triggered".
        assert!(evidence(&[], "", "demo-greeter", Some(137)).is_err());

        // Exit 1 with the max-turns attachment is a normal stop.
        let (calls, log) = load("invoke-max-turns.jsonl");
        let ev = evidence(&calls, &log, "demo-greeter", Some(1)).unwrap();
        assert!(ev.max_turns_reached && ev.triggered);

        // In the report, the failed run counts as an error and stays out of the rate.
        let p = plan(1, 0, 2, 1);
        let results = vec![
            RunResult { skill: 0, kind: PromptKind::Should, prompt: 0, outcome: Ok(RunEvidence::default()) },
            RunResult {
                skill: 0,
                kind: PromptKind::Should,
                prompt: 0,
                outcome: evidence(&[], "", "k0", Some(1)).map_err(|e| e.to_string()),
            },
        ];
        let rep = build_report(&p, &results, &TriggerRunOptions::default());
        assert_eq!(rep.skills[0].should, Rate { triggered: 0, runs: 1 });
        assert_eq!(rep.skills[0].prompts[0].errors, 1);
    }

    #[test]
    fn installs_skill_without_prompts_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let all = super::super::skills::find_skills(&root).unwrap();
        let greeter = all.iter().find(|s| s.name == "greeter").unwrap();
        let ws = tempfile::tempdir().unwrap();
        install_skills(ws.path(), greeter, &all).unwrap();
        let base = ws.path().join(".claude/skills");
        assert!(base.join("greeter/SKILL.md").is_file());
        assert!(!base.join("greeter").join(PROMPTS_FILE).exists());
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
        eprintln!("{}", crate::trigger::render_text(&report));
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
            ledger: Some(crate::evidence::LedgerTarget { root: root.clone(), source: "trigger".into() }),
            ..Default::default()
        };
        let ctx = LedgerCtx::new(&p, &opts).unwrap();
        let ev = RunEvidence { triggered: true, skills_invoked: vec!["k0".into()], tokens: 7, ..Default::default() };
        ctx.record(&p, &Job { skill: 0, kind: PromptKind::ShouldNot, prompt: 0 }, &ev, None, opts.model.clone());
        let recs = crate::ledger::read(&root);
        assert_eq!(recs.len(), 1);
        let r = &recs[0];
        assert_eq!(r.arm, crate::ledger::Arm::Trigger { skill: "k0".into(), expect: "should_not".into() });
        assert!(!r.passed, "triggered on a should-not prompt");
        assert_eq!((r.skill_invoked, r.tokens, r.source.as_str()), (Some(true), Some(7), "trigger"));
        assert_eq!(r.test_path, PathBuf::from("skills/k0/SKILL.md"));
        assert_eq!(r.steering_hash.len(), 8);
        // No ledger target: nothing recorded.
        assert!(LedgerCtx::new(&p, &TriggerRunOptions::default()).is_none());
    }
}
