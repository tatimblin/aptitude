//! `aptitude check`: the CI / pre-push command.
//!
//! 1. Lint, exactly as `aptitude lint` (config, presets, coverage).
//! 2. Work out which steering changed: with `--changed[=<base>]`, the files changed since the
//!    merge-base with `<base>` (default `origin/HEAD`, then `main` / `master`), including
//!    uncommitted and untracked files; without `--changed`, all steering.
//! 3. Run the aptitude tests whose coverage includes a changed source (or whose own file
//!    changed), and the trigger prompts of changed skills that have a prompts file.
//! 4. Print one summary. Exit 1 on a lint error, a failing selected test, a run that could
//!    not execute, or a trigger rate outside `trigger.min_should` / `trigger.max_should_not`
//!    when you set them. Unset thresholds only report (design doc §6.2: thresholds are yours).
//!
//! `--no-run` stops after lint and selection and prints what would run.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

/// Arguments of `aptitude check`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct CheckArgs {
    /// Only check steering changed since <BASE> (default: the merge-base with origin/HEAD,
    /// main or master). Without --changed, everything is checked
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "BASE")]
    pub changed: Option<String>,

    /// Lint and select only: print what would run
    #[arg(long)]
    pub no_run: bool,

    /// Print the report as JSON
    #[arg(long)]
    pub json: bool,

    /// With --changed: also run each selected test on the base steering and the changed
    /// steering (--runs each, ledger runs reused) and print how the tool calls differ
    #[arg(long, requires = "changed")]
    pub behavior_diff: bool,

    /// Runs per side for --behavior-diff
    #[arg(long, default_value_t = 2, value_name = "N")]
    pub runs: usize,

    /// Only these selected tests (repeatable); skips trigger prompts
    #[arg(long, value_name = "PATH")]
    pub test: Vec<PathBuf>,

    /// Model for the test runs
    #[arg(long)]
    pub model: Option<String>,
}

/// `trigger.min_should` / `trigger.max_should_not` from `.aptitude.yaml`, as rates in
/// `0..=1`. Unset means report only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerThresholds {
    /// Fail when a skill's should-trigger rate is below this.
    pub min_should: Option<f64>,
    /// Fail when a skill's should-not-trigger rate is above this.
    pub max_should_not: Option<f64>,
}

impl TriggerThresholds {
    /// Read the thresholds from the config file at `path` (other keys are ignored).
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct File {
            trigger: TriggerThresholds,
        }
        let Some(path) = path else { return Ok(Self::default()) };
        let text = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let t = serde_yaml::from_str::<File>(&text)
            .with_context(|| format!("Failed to parse {}", path.display()))?
            .trigger;
        for (k, v) in [("min_should", t.min_should), ("max_should_not", t.max_should_not)] {
            if v.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
                bail!("{}: trigger.{k} must be a rate between 0 and 1", path.display());
            }
        }
        Ok(t)
    }
}

/// The commit changes are measured against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Base {
    /// What was asked for or detected (`origin/HEAD`, `main`, a sha, ...).
    pub name: String,
    /// The merge-base of `name` and `HEAD`.
    pub sha: String,
}

fn git(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Refs tried, in order, when `--changed` has no value.
pub const DEFAULT_BASES: &[&str] = &["origin/HEAD", "main", "master", "origin/main", "origin/master"];

/// The base for `--changed`: the merge-base of `explicit` (or the first of
/// [`DEFAULT_BASES`] that exists) with `HEAD`.
pub fn detect_base(repo: &Path, explicit: Option<&str>) -> anyhow::Result<Base> {
    let merge_base = |name: &str| -> anyhow::Result<Base> {
        git(repo, &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])?;
        let sha = git(repo, &["merge-base", name, "HEAD"])?.trim().to_string();
        Ok(Base { name: name.to_string(), sha })
    };
    match explicit.filter(|s| !s.is_empty()) {
        Some(name) => merge_base(name).with_context(|| format!("--changed={name}: not a commit in this repo")),
        None => DEFAULT_BASES.iter().find_map(|b| merge_base(b).ok()).with_context(|| {
            format!(
                "no base to compare with: none of {} exists. Pass --changed=<base>",
                DEFAULT_BASES.join(", ")
            )
        }),
    }
}

/// Files changed since `base` (committed, staged, unstaged and untracked), relative to
/// `root`; files outside `root` are dropped.
pub fn changed_files(root: &Path, base: &str) -> anyhow::Result<Vec<PathBuf>> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?.trim());
    let top = top.canonicalize().unwrap_or(top);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut out = Vec::new();
    let diff = git(&top, &["diff", "--name-only", "-z", base])?;
    let untracked = git(&top, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for f in diff.split('\0').chain(untracked.split('\0')).filter(|f| !f.is_empty()) {
        if let Ok(rel) = top.join(f).strip_prefix(&root) {
            let rel = rel.to_path_buf();
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// A skill `check` may run trigger prompts for.
#[derive(Debug, Clone)]
pub struct SkillCandidate {
    pub skill: crate::trigger::TriggerSkill,
    /// Repo-relative skill directory.
    pub dir: PathBuf,
    /// Repo-relative prompts file, when it exists.
    pub prompts: Option<PathBuf>,
}

/// A selected test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedTest {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    /// The changed files that selected it.
    pub because: Vec<PathBuf>,
}

/// What a check will run.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Changed steering sources (all sources without `--changed`).
    pub changed_sources: Vec<PathBuf>,
    pub tests: Vec<SelectedTest>,
    /// Changed skills with a prompts file.
    pub skills: Vec<SkillCandidate>,
    /// Changed skills without one (reported, not run).
    pub skills_without_prompts: Vec<String>,
}

/// Select tests and skills for `changed` (repo-relative files; `None` = everything).
///
/// A test is selected when coverage maps a changed source to it, or its own file changed.
/// A skill is selected when a changed file is under its directory or is its prompts file.
pub fn select(
    model: &crate::steering::SteeringModel,
    coverage: &crate::steering::Coverage,
    changed: Option<&[PathBuf]>,
    skills: &[SkillCandidate],
) -> Selection {
    let is_changed = |p: &Path| changed.is_none_or(|c| c.iter().any(|f| f == p));
    let mut sel = Selection {
        changed_sources: model.sources.iter().map(|s| s.path.clone()).filter(|p| is_changed(p)).collect(),
        ..Default::default()
    };
    let add = |sel: &mut Selection, t: &crate::steering::TestRef, why: &Path| {
        match sel.tests.iter_mut().find(|s| s.test == t.test_path) {
            Some(s) => {
                if !s.because.iter().any(|b| b == why) {
                    s.because.push(why.to_path_buf());
                }
            }
            None => sel.tests.push(SelectedTest {
                test: t.test_path.clone(),
                name: t.name.clone(),
                because: vec![why.to_path_buf()],
            }),
        }
    };
    for (source, tests) in &coverage.by_source {
        if sel.changed_sources.contains(source) {
            for t in tests {
                add(&mut sel, t, source);
            }
        }
    }
    if let Some(changed) = changed {
        for t in coverage.by_source.values().flatten() {
            if changed.contains(&t.test_path) {
                add(&mut sel, t, &t.test_path.clone());
            }
        }
    }
    sel.tests.sort_by(|a, b| a.test.cmp(&b.test));
    for c in skills {
        let touched = changed.is_none_or(|files| {
            files.iter().any(|f| f.starts_with(&c.dir) || c.prompts.as_deref() == Some(f.as_path()))
        });
        if !touched {
            continue;
        }
        if c.prompts.is_some() {
            sel.skills.push(c.clone());
        } else {
            sel.skills_without_prompts.push(c.skill.name.clone());
        }
    }
    sel
}

/// Runs what a check selected. [`LiveCheckRunner`] runs the agent; tests inject a stub.
pub trait CheckRunner {
    /// Run one test (repo-relative path) and return its report.
    fn run_test(&self, root: &Path, test: &Path) -> anyhow::Result<crate::report::TestReport>;
    /// Run the trigger prompts of `skills`.
    fn run_triggers(&self, skills: &[SkillCandidate]) -> anyhow::Result<crate::trigger::TriggerReport>;
}

/// One selected test's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRow {
    pub test: PathBuf,
    pub name: String,
    pub because: Vec<PathBuf>,
    /// `None` with `--no-run` or when the run errored.
    pub passed: Option<bool>,
    /// Ids of failed assertions.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub failed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// Facts from the run's session log (see [`crate::evidence`]).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub evidence: Option<crate::evidence::Evidence>,
}

/// `check:` in `.aptitude.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckConfig {
    /// Run a changed skill's trigger prompts with every other skill installed too, so
    /// competition between skills shows up (default true).
    pub trigger_siblings: bool,
}

impl Default for CheckConfig {
    fn default() -> Self {
        Self { trigger_siblings: true }
    }
}

impl CheckConfig {
    /// Read `check:` from the config file at `path` (other keys are ignored).
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct File {
            check: CheckConfig,
        }
        let Some(path) = path else { return Ok(Self::default()) };
        let text = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        Ok(serde_yaml::from_str::<File>(&text)
            .with_context(|| format!("Failed to parse {}", path.display()))?
            .check)
    }
}

/// One skill's trigger rates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerRow {
    pub skill: String,
    pub prompts: PathBuf,
    pub should: Option<crate::trigger::Rate>,
    pub should_not: Option<crate::trigger::Rate>,
    /// Configured thresholds this skill's rates are outside of.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub breaches: Vec<String>,
}

/// Lint counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintCounts {
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
}

/// The result of `aptitude check`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckReport {
    pub lint: LintCounts,
    /// Every lint finding.
    pub diagnostics: Vec<crate::lint::Diagnostic>,
    /// The base of `--changed`; `None` checks everything.
    pub base: Option<Base>,
    pub changed_sources: Vec<PathBuf>,
    /// Whether tests and triggers were run (false with `--no-run`).
    pub ran: bool,
    pub tests: Vec<TestRow>,
    pub triggers: Vec<TriggerRow>,
    /// Changed skills with no prompts file (not run).
    pub skills_without_prompts: Vec<String>,
    /// Why the trigger runs could not execute.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub trigger_error: Option<String>,
    pub thresholds: TriggerThresholds,
    /// Warnings from coverage (tests that could not be loaded).
    pub warnings: Vec<String>,
    pub exit_code: i32,
    /// `--behavior-diff`: per test, how the tool calls on the base and changed steering differ.
    #[cfg(feature = "yaml")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub behavior: Vec<super::behavior_diff::TestDiff>,
    /// Trigger prompts ran with every other skill installed (`check.trigger_siblings`).
    #[serde(default)]
    pub trigger_with_siblings: bool,
    /// Assertion discrimination for the selected tests, from the run ledger.
    #[cfg(feature = "yaml")]
    #[serde(default)]
    pub discrimination: Vec<crate::stats::TestStats>,
    /// The `stats:` settings the discrimination labels used.
    #[cfg(feature = "yaml")]
    #[serde(default)]
    pub stats_config: crate::stats::StatsConfig,
}

/// The configured thresholds `s`'s rates are outside of.
pub fn breaches(s: &crate::trigger::SkillReport, t: &TriggerThresholds) -> Vec<String> {
    let mut out = Vec::new();
    if let (Some(min), Some(r)) = (t.min_should, s.should.rate()) {
        if r < min {
            out.push(format!("should rate {} is below trigger.min_should {min}", s.should));
        }
    }
    if let (Some(max), Some(r)) = (t.max_should_not, s.should_not.rate()) {
        if r > max {
            out.push(format!("should-not rate {} is above trigger.max_should_not {max}", s.should_not));
        }
    }
    out
}

/// 1 if lint has errors, a selected test failed or errored, the trigger runs errored, or a
/// configured trigger threshold was breached; else 0.
pub fn exit_code(r: &CheckReport) -> i32 {
    let failed = r.lint.errors > 0
        || r.tests.iter().any(|t| t.passed == Some(false) || t.error.is_some())
        || r.trigger_error.is_some()
        || r.triggers.iter().any(|t| !t.breaches.is_empty());
    i32::from(failed)
}

/// Everything `check` gathers before running.
pub struct CheckInput {
    pub lint: crate::lint::LintResult,
    pub base: Option<Base>,
    pub selection: Selection,
    pub thresholds: TriggerThresholds,
    pub warnings: Vec<String>,
}

/// Run the selection (unless `no_run`) and build the report.
pub fn execute(
    root: &Path,
    input: CheckInput,
    no_run: bool,
    runner: &dyn CheckRunner,
    progress: &dyn Fn(&str),
) -> CheckReport {
    let (errors, warnings, infos) = input.lint.counts();
    let sel = input.selection;
    let mut report = CheckReport {
        lint: LintCounts { errors, warnings, infos },
        diagnostics: input.lint.diagnostics,
        base: input.base,
        changed_sources: sel.changed_sources,
        ran: !no_run,
        tests: Vec::new(),
        triggers: Vec::new(),
        skills_without_prompts: sel.skills_without_prompts,
        trigger_error: None,
        thresholds: input.thresholds,
        warnings: input.warnings,
        exit_code: 0,
        trigger_with_siblings: false,
        #[cfg(feature = "yaml")]
        discrimination: Vec::new(),
        #[cfg(feature = "yaml")]
        stats_config: Default::default(),
        #[cfg(feature = "yaml")]
        behavior: Vec::new(),
    };
    for t in sel.tests {
        let mut row =
            TestRow {
                test: t.test,
                name: t.name,
                because: t.because,
                passed: None,
                failed: Vec::new(),
                error: None,
                evidence: None,
            };
        if !no_run {
            progress(&format!("running {}", row.test.display()));
            match runner.run_test(root, &row.test) {
                Ok(rep) => {
                    row.passed = Some(rep.passed());
                    row.failed = rep.assertions.iter().filter(|a| !a.passed).map(|a| a.id.clone()).collect();
                    row.evidence = rep.evidence;
                }
                Err(e) => row.error = Some(format!("{e:#}")),
            }
        }
        report.tests.push(row);
    }
    report.triggers = sel
        .skills
        .iter()
        .map(|c| TriggerRow {
            skill: c.skill.name.clone(),
            prompts: c.prompts.clone().unwrap_or_default(),
            should: None,
            should_not: None,
            breaches: Vec::new(),
        })
        .collect();
    if !no_run && !sel.skills.is_empty() {
        let names: Vec<&str> = sel.skills.iter().map(|c| c.skill.name.as_str()).collect();
        progress(&format!("running trigger prompts for {}", names.join(", ")));
        match runner.run_triggers(&sel.skills) {
            Ok(tr) => {
                report.trigger_with_siblings = tr.with_siblings;
                for row in &mut report.triggers {
                    if let Some(s) = tr.skills.iter().find(|s| s.name == row.skill) {
                        row.should = Some(s.should);
                        row.should_not = Some(s.should_not);
                        row.breaches = breaches(s, &report.thresholds);
                    }
                }
            }
            Err(e) => report.trigger_error = Some(format!("{e:#}")),
        }
    }
    report.exit_code = exit_code(&report);
    report
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// The one-screen summary.
pub fn render_text(r: &CheckReport) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "lint: {}, {}, {} info",
        plural(r.lint.errors, "error"),
        plural(r.lint.warnings, "warning"),
        r.lint.infos
    );
    match &r.base {
        Some(b) => {
            let short = &b.sha[..b.sha.len().min(10)];
            let list: Vec<String> = r.changed_sources.iter().map(|p| p.display().to_string()).collect();
            let _ = writeln!(
                s,
                "changed since {} ({short}): {}",
                b.name,
                if list.is_empty() { "no steering sources".into() } else { list.join(", ") }
            );
        }
        None => {
            let _ = writeln!(s, "scope: all steering ({})", plural(r.changed_sources.len(), "source"));
        }
    }
    for w in &r.warnings {
        let _ = writeln!(s, "  warning: {w}");
    }
    if r.tests.is_empty() {
        let _ = writeln!(s, "tests: none selected");
    } else if !r.ran {
        let _ = writeln!(s, "tests: {} would run", r.tests.len());
    } else {
        let passed = r.tests.iter().filter(|t| t.passed == Some(true)).count();
        let _ = writeln!(s, "tests: {passed} passed, {} failed", r.tests.len() - passed);
    }
    for t in &r.tests {
        let status = match (r.ran, t.passed, &t.error) {
            (false, ..) => "run ",
            (_, Some(true), _) => "pass",
            (_, _, Some(_)) => "ERR ",
            _ => "FAIL",
        };
        let why: Vec<String> = t.because.iter().map(|p| p.display().to_string()).collect();
        let _ = writeln!(s, "  {status}  {}  (changed: {})", t.test.display(), why.join(", "));
        if !t.failed.is_empty() {
            let _ = writeln!(s, "        failed: {}", t.failed.join(", "));
        }
        if let Some(e) = &t.error {
            let _ = writeln!(s, "        error: {e}");
        }
        if let Some(ev) = &t.evidence {
            for n in ev.notes(t.passed == Some(true)) {
                let _ = writeln!(s, "        {n}");
            }
        }
    }
    #[cfg(feature = "yaml")]
    if !r.tests.is_empty() {
        s.push_str(&crate::stats::render_text(&r.discrimination, &r.stats_config));
    }
    if r.triggers.is_empty() && r.skills_without_prompts.is_empty() {
        let _ = writeln!(s, "trigger: no changed skill with prompts");
    } else {
        let _ = writeln!(s, "trigger:{}", if r.trigger_with_siblings { " (with siblings installed)" } else { "" });
    }
    for t in &r.triggers {
        match (t.should, t.should_not) {
            (Some(a), Some(b)) => {
                let _ = writeln!(s, "  {}  should {a}  should-not {b}", t.skill);
            }
            _ => {
                let _ = writeln!(s, "  {}  {} ({})", t.skill, if r.ran { "not run" } else { "would run" }, t.prompts.display());
            }
        }
        for b in &t.breaches {
            let _ = writeln!(s, "        {b}");
        }
    }
    for name in &r.skills_without_prompts {
        let _ = writeln!(s, "  {name}  no prompts file; skipped (draft one with `aptitude trigger {name} --generate`)");
    }
    if let Some(e) = &r.trigger_error {
        let _ = writeln!(s, "  error: {e}");
    }
    if r.ran && !r.triggers.is_empty() && r.thresholds.min_should.is_none() && r.thresholds.max_should_not.is_none() {
        let _ = writeln!(s, "  (rates are reported only: set trigger.min_should / trigger.max_should_not to fail on them)");
    }
    let _ = writeln!(s, "{}", if r.exit_code == 0 { "check: ok" } else { "check: failed" });
    s
}

/// The prompts file of `skill` (single place to follow the prompts-file location): the
/// configured `trigger.prompts` file, else the deprecated in-skill one, else the configured
/// path (which does not exist).
fn prompts_file(skill: &crate::trigger::TriggerSkill, loc: &crate::trigger::PromptsLocation) -> PathBuf {
    loc.existing(skill).unwrap_or_else(|| loc.path(skill))
}

/// The skills under `root` that are in `model` (so fixture skills are left out).
fn skill_candidates(
    root: &Path,
    model: &crate::steering::SteeringModel,
    loc: &crate::trigger::PromptsLocation,
) -> anyhow::Result<Vec<SkillCandidate>> {
    let mut out = Vec::new();
    for skill in crate::trigger::find_skills(root)? {
        if model.source(&skill.skill_md).is_none() {
            continue;
        }
        let dir = skill.dir.strip_prefix(root).map(Path::to_path_buf).unwrap_or_else(|_| skill.dir.clone());
        let pf = prompts_file(&skill, loc);
        let prompts = pf.is_file().then(|| pf.strip_prefix(root).map(Path::to_path_buf).unwrap_or(pf));
        out.push(SkillCandidate { skill, dir, prompts });
    }
    Ok(out)
}

/// Lint, select and (unless `--no-run`) run, for the project at `root`.
#[cfg(feature = "yaml")]
pub fn check_at(
    root: &Path,
    args: &CheckArgs,
    runner: &dyn CheckRunner,
    progress: &dyn Fn(&str),
) -> anyhow::Result<CheckReport> {
    use crate::lint::{engine, LintConfig};
    let root = root.canonicalize().with_context(|| format!("Repo root not found: {}", root.display()))?;
    let (cfg, cfg_path) = LintConfig::discover(&root)?;
    let thresholds = TriggerThresholds::load(cfg_path.as_deref())?;
    let config = crate::config::Config::try_discover(&root)?.map(|(c, _)| c).unwrap_or_default();
    let scfg = super::steering_config(&root, &cfg.steering);
    let model = crate::steering::build(&root, &scfg)?;
    let (coverage, mut warnings) = crate::experiment::coverage::build(&root, &config, &model)?;

    let (base, changed) = match &args.changed {
        Some(b) => {
            let base = detect_base(&root, Some(b.as_str()).filter(|s| !s.is_empty()))?;
            let files = changed_files(&root, &base.sha)?;
            (Some(base), Some(files))
        }
        None => (None, None),
    };
    // With a base, the diff rules compare the steering there with the steering now.
    let base_model = match &base {
        Some(b) => match crate::lint::diff::build_base(&root, &b.sha, &scfg) {
            Ok(m) => Some(m),
            Err(e) => {
                warnings.push(format!("diff rules off: could not build the steering at {}: {e:#}", b.sha));
                None
            }
        },
        None => None,
    };
    let mut lint =
        engine::lint_against(&model, base_model.as_ref().map(|(_, m)| m), &cfg, cfg_path.as_deref(), Some(&coverage), &[])?;
    super::lint::add_open_rates(&root, &model, &mut lint.diagnostics);
    let loc = crate::trigger::PromptsLocation::from_config(cfg_path.as_deref(), &root, &cfg.trigger.prompts);
    let skills = skill_candidates(&root, &model, &loc)?;
    let mut selection = select(&model, &coverage, changed.as_deref(), &skills);
    if !args.test.is_empty() {
        let wanted: Vec<PathBuf> = args.test.iter().map(|t| rel_to_root(&root, t)).collect();
        selection.tests.retain(|t| wanted.contains(&t.test));
        selection.skills.clear();
        selection.skills_without_prompts.clear();
    }
    let tests: Vec<PathBuf> = selection.tests.iter().map(|t| t.test.clone()).collect();
    let input = CheckInput { lint, base, selection, thresholds, warnings };
    let mut report = execute(&root, input, args.no_run, runner, progress);
    report.stats_config = crate::stats::StatsConfig::load(cfg_path.as_deref())?;
    if args.behavior_diff && !args.no_run {
        match &base_model {
            Some((tree, _)) => {
                let s = super::behavior_diff::Settings {
                    root: &root,
                    config: &config,
                    model: args.model.as_deref(),
                    runs: args.runs.max(1),
                    base_root: &tree.root,
                };
                for t in &tests {
                    report.behavior.push(super::behavior_diff::run_test(&s, t, None, progress));
                }
            }
            None => report.warnings.push("--behavior-diff: no base steering to run against".into()),
        }
    }
    report.discrimination =
        crate::stats::compute(&root, &crate::ledger::read(&root), Some(&tests), &report.stats_config);
    Ok(report)
}

/// `p` (cwd-relative or absolute) relative to `root`.
#[cfg(feature = "yaml")]
fn rel_to_root(root: &Path, p: &Path) -> PathBuf {
    let abs = std::env::current_dir().map(|c| c.join(p)).unwrap_or_else(|_| p.to_path_buf());
    let abs = abs.canonicalize().unwrap_or(abs);
    abs.strip_prefix(root).map(Path::to_path_buf).unwrap_or_else(|_| p.to_path_buf())
}

/// Runs tests through `execute_test_with_options` and triggers through `trigger::execute`.
#[cfg(feature = "yaml")]
pub struct LiveCheckRunner {
    /// Runner config (`defaults:`).
    pub config: crate::config::Config,
    /// `trigger:` settings (runs, max_turns, max_runs, confirm_runs).
    pub trigger: crate::lint::config::TriggerConfig,
    /// Where the trigger prompts files live.
    pub prompts: crate::trigger::PromptsLocation,
    /// Skills installed alongside each skill under test (`check.trigger_siblings`).
    pub siblings: Vec<crate::trigger::TriggerSkill>,
    /// Where runs are recorded.
    pub ledger: Option<crate::evidence::LedgerTarget>,
    /// Model for test runs (`--model`).
    pub model: Option<String>,
}

#[cfg(feature = "yaml")]
impl CheckRunner for LiveCheckRunner {
    fn run_test(&self, root: &Path, test: &Path) -> anyhow::Result<crate::report::TestReport> {
        let path = root.join(test);
        let (t, o) = crate::yaml::load_test_with_options(&path)?;
        let mut opts = crate::execute::RunOptions::new();
        opts.config = self.config.clone();
        opts.ledger = self.ledger.clone();
        opts.cli.model = self.model.clone();
        crate::execute::execute_test_with_options(&t, &o, &path, &opts)
    }

    fn run_triggers(&self, skills: &[SkillCandidate]) -> anyhow::Result<crate::trigger::TriggerReport> {
        use crate::trigger::{self, TriggerPlan, TriggerRunOptions};
        let mut planned = Vec::new();
        for c in skills {
            planned.push((c.skill.clone(), trigger::load_prompts(&c.skill, &self.prompts)?));
        }
        let plan = TriggerPlan { skills: planned, runs: self.trigger.runs.max(1) };
        eprintln!("{}", plan.describe());
        plan.check_budget(self.trigger.max_runs)?;
        let opts = TriggerRunOptions {
            max_turns: self.trigger.max_turns,
            model: None,
            siblings: self.siblings.clone(),
            parallel: 0,
            allow_mcp: self.config.defaults.mcp == Some(crate::config::McpMode::Allow),
            confirm_runs: self.trigger.confirm_runs,
            max_runs: self.trigger.max_runs,
            ledger: self.ledger.clone(),
        };
        let progress = |done: usize, total: usize| {
            eprint!("\r  {done}/{total} trigger runs done");
            if done == total {
                eprintln!();
            }
        };
        trigger::execute(&plan, &opts, &progress)
    }
}

/// Run `aptitude check`; returns the exit code.
#[cfg(feature = "yaml")]
pub fn run(args: &CheckArgs) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    let root = super::lint::project_root(&cwd);
    let (cfg, cfg_path) = crate::lint::LintConfig::discover(&root)?;
    let config = crate::config::Config::try_discover(&root)?.map(|(c, _)| c).unwrap_or_default();
    let prompts = crate::trigger::PromptsLocation::from_config(cfg_path.as_deref(), &root, &cfg.trigger.prompts);
    let siblings = if CheckConfig::load(cfg_path.as_deref())?.trigger_siblings {
        crate::trigger::find_skills(&root)?
    } else {
        Vec::new()
    };
    let ledger = Some(crate::evidence::LedgerTarget { root: root.clone(), source: "check".into() });
    let runner = LiveCheckRunner { config, trigger: cfg.trigger.clone(), prompts, siblings, ledger, model: args.model.clone() };
    let report = check_at(&root, args, &runner, &|l| eprintln!("  {l}"))?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        if !report.diagnostics.is_empty() {
            let lint = crate::lint::LintResult { diagnostics: report.diagnostics.clone(), rules_run: Vec::new() };
            print!("{}", crate::lint::output::render_text(&lint));
            println!();
        }
        print!("{}", render_text(&report));
        print!("{}", super::behavior_diff::render(&report.behavior));
    }
    Ok(report.exit_code)
}

/// Run `aptitude check`; needs the `yaml` feature (the tests are YAML files).
#[cfg(not(feature = "yaml"))]
pub fn run(args: &CheckArgs) -> anyhow::Result<i32> {
    let _ = args;
    anyhow::bail!("aptitude check needs the `yaml` feature")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{AssertionReport, TestReport};
    use crate::steering::{Coverage, Load, Source, SourceKind, SteeringModel, TestRef};
    use crate::trigger::{Rate, SkillReport, TriggerReport, TriggerSkill};
    use std::cell::RefCell;

    fn source(p: &str) -> Source {
        Source { path: p.into(), kind: SourceKind::ClaudeMd, load: Load::Always, tokens: 1, frontmatter: None, skill: None }
    }

    fn tref(p: &str) -> TestRef {
        TestRef { test_path: p.into(), name: p.into() }
    }

    fn model() -> SteeringModel {
        SteeringModel {
            version: 1,
            root: "/r".into(),
            sources: vec![source("CLAUDE.md"), source("db/CLAUDE.md"), source("skills/x/SKILL.md")],
            items: vec![],
        }
    }

    fn coverage() -> Coverage {
        let mut c = Coverage::default();
        c.by_source.insert("CLAUDE.md".into(), vec![tref("tests/a/t.aptitude.yaml"), tref("tests/b/t.aptitude.yaml")]);
        c.by_source.insert("db/CLAUDE.md".into(), vec![tref("tests/b/t.aptitude.yaml")]);
        c.by_source.insert("skills/x/SKILL.md".into(), vec![tref("tests/x/t.aptitude.yaml")]);
        c
    }

    fn skill(name: &str, prompts: bool) -> SkillCandidate {
        let dir = PathBuf::from(format!("skills/{name}"));
        SkillCandidate {
            skill: TriggerSkill {
                name: name.into(),
                dir: PathBuf::from("/r").join(&dir),
                skill_md: dir.join("SKILL.md"),
                description: String::new(),
                description_line: 0,
                body: String::new(),
            },
            prompts: prompts.then(|| dir.join("aptitude.triggers.yaml")),
            dir,
        }
    }

    fn names(sel: &Selection) -> Vec<String> {
        sel.tests.iter().map(|t| t.test.display().to_string()).collect()
    }

    #[test]
    fn selection_follows_changed_sources() {
        let (m, c) = (model(), coverage());
        let skills = [skill("x", true), skill("y", false)];
        let p = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();

        // Only db/CLAUDE.md changed: only test b.
        let sel = select(&m, &c, Some(&p(&["db/CLAUDE.md", "src/main.rs"])), &skills);
        assert_eq!(sel.changed_sources, p(&["db/CLAUDE.md"]));
        assert_eq!(names(&sel), ["tests/b/t.aptitude.yaml"]);
        assert!(sel.skills.is_empty() && sel.skills_without_prompts.is_empty());

        // Root CLAUDE.md and db: test b once, with both reasons.
        let sel = select(&m, &c, Some(&p(&["CLAUDE.md", "db/CLAUDE.md"])), &skills);
        assert_eq!(names(&sel), ["tests/a/t.aptitude.yaml", "tests/b/t.aptitude.yaml"]);
        assert_eq!(sel.tests[1].because, p(&["CLAUDE.md", "db/CLAUDE.md"]));

        // A skill script changed: the skill's trigger prompts, but not its test (the script
        // is not a steering source). The test file itself changing selects the test.
        let sel = select(&m, &c, Some(&p(&["skills/x/scripts/run.sh", "tests/x/t.aptitude.yaml"])), &skills);
        assert_eq!(names(&sel), ["tests/x/t.aptitude.yaml"]);
        assert_eq!(sel.skills.len(), 1);
        // A changed skill with no prompts file is reported, not run.
        let sel = select(&m, &c, Some(&p(&["skills/y/SKILL.md"])), &skills);
        assert_eq!(sel.skills_without_prompts, ["y"]);

        // Nothing changed: nothing selected.
        let sel = select(&m, &c, Some(&[]), &skills);
        assert!(sel.tests.is_empty() && sel.skills.is_empty() && sel.changed_sources.is_empty());

        // No --changed: everything.
        let sel = select(&m, &c, None, &skills);
        assert_eq!(sel.changed_sources.len(), 3);
        assert_eq!(sel.tests.len(), 3);
        assert_eq!(sel.skills.len(), 1);
        assert_eq!(sel.skills_without_prompts, ["y"]);
    }

    /// Stub: tests pass unless their path contains "fail"; triggers return fixed rates.
    struct Stub {
        tests: RefCell<Vec<PathBuf>>,
        trigger: Option<(Rate, Rate)>,
    }

    impl CheckRunner for Stub {
        fn run_test(&self, _root: &Path, test: &Path) -> anyhow::Result<TestReport> {
            self.tests.borrow_mut().push(test.to_path_buf());
            if test.to_string_lossy().contains("error") {
                bail!("agent not available");
            }
            let passed = !test.to_string_lossy().contains("fail");
            Ok(TestReport {
                assertions: vec![AssertionReport { id: "a1".into(), description: "d".into(), passed, message: None }],
                evidence: (!passed).then(|| crate::evidence::Evidence {
                    skills_installed: vec!["x".into()],
                    skill_not_invoked: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
        }
        fn run_triggers(&self, skills: &[SkillCandidate]) -> anyhow::Result<TriggerReport> {
            let (should, should_not) = self.trigger.context("trigger budget exceeded")?;
            Ok(TriggerReport {
                runs_per_prompt: 3,
                confirm_runs: 0,
                confirm_skipped: 0,
                model: None,
                with_siblings: false,
                tokens: 0,
                skills: skills
                    .iter()
                    .map(|c| SkillReport {
                        name: c.skill.name.clone(),
                        skill_md: c.skill.skill_md.clone(),
                        description_line: 0,
                        should,
                        should_not,
                        prompts: vec![],
                        tokens: 0,
                        listed: vec![],
                        builtins_listed: vec![],
                        max_turns_reached: 0,
                    })
                    .collect(),
            })
        }
    }

    fn stub(trigger: Option<(Rate, Rate)>) -> Stub {
        Stub { tests: RefCell::new(vec![]), trigger }
    }

    fn input(tests: &[&str], skills: Vec<SkillCandidate>, errors: usize, th: TriggerThresholds) -> CheckInput {
        let diag = |sev| crate::lint::Diagnostic {
            rule: "stale-ref".into(),
            severity: sev,
            layer: crate::lint::diagnostic::Layer::Fact,
            origin: "aptitude".into(),
            path: "CLAUDE.md".into(),
            line: 1,
            item_id: None,
            message: "m".into(),
            evidence: vec![],
        };
        let mut lint = crate::lint::LintResult::default();
        lint.diagnostics.push(diag(crate::lint::diagnostic::Severity::Warning));
        for _ in 0..errors {
            lint.diagnostics.push(diag(crate::lint::diagnostic::Severity::Error));
        }
        CheckInput {
            lint,
            base: None,
            selection: Selection {
                changed_sources: vec!["CLAUDE.md".into()],
                tests: tests
                    .iter()
                    .map(|t| SelectedTest { test: t.into(), name: t.to_string(), because: vec!["CLAUDE.md".into()] })
                    .collect(),
                skills,
                skills_without_prompts: vec![],
            },
            thresholds: th,
            warnings: vec![],
        }
    }

    fn rate(t: u32, n: u32) -> Rate {
        Rate { triggered: t, runs: n }
    }

    #[test]
    fn exit_codes() {
        let root = Path::new("/r");
        let none = TriggerThresholds::default();
        let ok = Some((rate(1, 3), rate(3, 3)));
        // All pass; poor trigger rates but no thresholds: report only.
        let r = execute(root, input(&["tests/a"], vec![skill("x", true)], 0, none), false, &stub(ok), &|_| {});
        assert_eq!(r.exit_code, 0, "{r:?}");
        assert_eq!(r.lint.warnings, 1);
        assert_eq!(r.triggers[0].should, Some(rate(1, 3)));
        assert!(render_text(&r).contains("rates are reported only"));
        // A lint error.
        let r = execute(root, input(&["tests/a"], vec![], 1, none), false, &stub(ok), &|_| {});
        assert_eq!(r.exit_code, 1);
        // A failing test, and a test that could not run.
        let r = execute(root, input(&["tests/a", "tests/fail"], vec![], 0, none), false, &stub(ok), &|_| {});
        assert_eq!((r.exit_code, r.tests[1].passed), (1, Some(false)));
        assert_eq!(r.tests[1].failed, ["a1"]);
        assert!(render_text(&r).contains("tests: 1 passed, 1 failed"));
        // Run evidence travels with the row and is printed under it.
        assert!(r.tests[1].evidence.as_ref().is_some_and(|e| e.skill_not_invoked));
        assert!(render_text(&r).contains("skill not invoked (x) — failures below may be a trigger problem"));
        let r = execute(root, input(&["tests/error"], vec![], 0, none), false, &stub(ok), &|_| {});
        assert_eq!(r.exit_code, 1);
        assert!(r.tests[0].error.as_deref().unwrap().contains("agent not available"));
        // Thresholds set: breaching either fails.
        let th = TriggerThresholds { min_should: Some(0.8), max_should_not: None };
        let r = execute(root, input(&[], vec![skill("x", true)], 0, th), false, &stub(ok), &|_| {});
        assert_eq!(r.exit_code, 1);
        assert!(r.triggers[0].breaches[0].contains("below trigger.min_should 0.8"), "{r:?}");
        let th = TriggerThresholds { min_should: Some(0.3), max_should_not: Some(1.0) };
        let r = execute(root, input(&[], vec![skill("x", true)], 0, th), false, &stub(ok), &|_| {});
        assert_eq!(r.exit_code, 0);
        // Trigger runs that could not execute fail the check.
        let r = execute(root, input(&[], vec![skill("x", true)], 0, none), false, &stub(None), &|_| {});
        assert_eq!(r.exit_code, 1);
        assert!(r.trigger_error.is_some());
    }

    #[test]
    fn no_run_runs_nothing() {
        let s = stub(None);
        let r = execute(
            Path::new("/r"),
            input(&["tests/fail"], vec![skill("x", true)], 0, TriggerThresholds::default()),
            true,
            &s,
            &|_| {},
        );
        assert!(s.tests.borrow().is_empty());
        assert_eq!((r.exit_code, r.ran, r.tests[0].passed), (0, false, None));
        let text = render_text(&r);
        assert!(text.contains("tests: 1 would run") && text.contains("run   tests/fail"), "{text}");
        assert!(text.contains("x  would run"), "{text}");
    }

    #[test]
    fn thresholds_load_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".aptitude.yaml");
        std::fs::write(&p, "trigger: { runs: 2, min_should: 0.8 }\nprune: { runs: 3 }\n").unwrap();
        let t = TriggerThresholds::load(Some(&p)).unwrap();
        assert_eq!(t, TriggerThresholds { min_should: Some(0.8), max_should_not: None });
        assert_eq!(TriggerThresholds::load(None).unwrap(), TriggerThresholds::default());
        std::fs::write(&p, "trigger: { max_should_not: 20 }\n").unwrap();
        assert!(TriggerThresholds::load(Some(&p)).unwrap_err().to_string().contains("between 0 and 1"));
        // The lint config still parses the same file.
        std::fs::write(&p, "trigger: { runs: 2, min_should: 0.8 }\n").unwrap();
        assert_eq!(crate::lint::LintConfig::load(&p).unwrap().trigger.runs, 2);
    }

    #[test]
    fn check_config_loads_with_siblings_on_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".aptitude.yaml");
        std::fs::write(&p, "trigger: { runs: 2 }\n").unwrap();
        assert!(CheckConfig::load(Some(&p)).unwrap().trigger_siblings);
        assert!(CheckConfig::load(None).unwrap().trigger_siblings);
        std::fs::write(&p, "check: { trigger_siblings: false }\n").unwrap();
        assert!(!CheckConfig::load(Some(&p)).unwrap().trigger_siblings);
    }

    // -- git ----------------------------------------------------------------------------

    fn sh(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    /// A repo on `main` with CLAUDE.md, db/CLAUDE.md and one test per file, then a branch.
    fn git_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        sh(r, &["init", "-q", "-b", "main"]);
        write(&r.join("CLAUDE.md"), "# Root\n\n- Use pnpm.\n");
        write(&r.join("db/CLAUDE.md"), "# DB\n\n- Use migrations.\n");
        for (t, from, ws) in [("root", "../../CLAUDE.md", "CLAUDE.md"), ("db", "../../db/CLAUDE.md", "db/CLAUDE.md")] {
            write(&r.join(format!("tests/{t}/fixture/.keep")), "");
            write(
                &r.join(format!("tests/{t}/test.aptitude.yaml")),
                &format!("name: {t}\nprompt: p\nfixture: fixture\ncontext: [{{path: {ws}, from: {from}}}]\nassertions: []\n"),
            );
        }
        sh(r, &["add", "-A"]);
        sh(r, &["commit", "-q", "-m", "init"]);
        sh(r, &["checkout", "-q", "-b", "feature"]);
        d
    }

    struct Never;
    impl CheckRunner for Never {
        fn run_test(&self, _: &Path, _: &Path) -> anyhow::Result<TestReport> {
            panic!("--no-run must not run tests")
        }
        fn run_triggers(&self, _: &[SkillCandidate]) -> anyhow::Result<TriggerReport> {
            panic!("--no-run must not run triggers")
        }
    }

    #[test]
    fn base_detection() {
        let d = git_repo();
        let r = d.path();
        write(&r.join("x.txt"), "x");
        sh(r, &["add", "x.txt"]);
        sh(r, &["commit", "-q", "-m", "x"]);
        let main = git(r, &["rev-parse", "main"]).unwrap().trim().to_string();
        // No origin: falls back to main; the merge-base is main's tip, not HEAD.
        let b = detect_base(r, None).unwrap();
        assert_eq!(b, Base { name: "main".into(), sha: main.clone() });
        assert_eq!(detect_base(r, Some("main")).unwrap().sha, main);
        assert!(detect_base(r, Some("nope")).unwrap_err().to_string().contains("--changed=nope"));
        // Committed, unstaged and untracked changes all count.
        write(&r.join("db/CLAUDE.md"), "# DB\n\n- Use migrations. Always.\n");
        write(&r.join("new.md"), "n");
        let files = changed_files(r, &b.sha).unwrap();
        assert_eq!(files, [PathBuf::from("db/CLAUDE.md"), "new.md".into(), "x.txt".into()]);
        // No main/master/origin: an error that says what to pass.
        let lone = tempfile::tempdir().unwrap();
        sh(lone.path(), &["init", "-q", "-b", "trunk"]);
        write(&lone.path().join("a"), "a");
        sh(lone.path(), &["add", "a"]);
        sh(lone.path(), &["commit", "-q", "-m", "a"]);
        assert!(detect_base(lone.path(), None).unwrap_err().to_string().contains("Pass --changed=<base>"));
    }

    #[test]
    fn check_changed_no_run_on_a_git_repo() {
        let d = git_repo();
        let r = d.path().canonicalize().unwrap();
        write(&r.join("db/CLAUDE.md"), "# DB\n\n- Use migrations. Always.\n");
        let args = CheckArgs { changed: Some(String::new()), no_run: true, json: false, ..Default::default() };
        let rep = check_at(&r, &args, &Never, &|_| {}).unwrap();
        assert_eq!(rep.base.as_ref().unwrap().name, "main");
        assert_eq!(rep.changed_sources, [PathBuf::from("db/CLAUDE.md")]);
        let tests: Vec<_> = rep.tests.iter().map(|t| t.test.clone()).collect();
        assert_eq!(tests, [PathBuf::from("tests/db/test.aptitude.yaml")]);
        assert_eq!(rep.exit_code, 0, "{rep:?}");
        let text = render_text(&rep);
        assert!(text.contains("changed since main (") && text.contains("): db/CLAUDE.md"), "{text}");
        assert!(text.contains("run   tests/db/test.aptitude.yaml  (changed: db/CLAUDE.md)"), "{text}");

        // The diff rules compare with the base: reordered steps are reported.
        write(&r.join("CLAUDE.md"), "# Root\n\n1. Fetch the calendar data first.\n2. Write the plan file now.\n3. Commit the plan file.\n");
        sh(&r, &["commit", "-qam", "ordered"]);
        sh(&r, &["checkout", "-q", "-b", "soft"]);
        write(&r.join("CLAUDE.md"), "# Root\n\n1. Write the plan file now.\n2. Fetch the calendar data first.\n3. Commit the plan file.\n");
        let args = CheckArgs { changed: Some("feature".into()), no_run: true, json: false, ..Default::default() };
        let rep = check_at(&r, &args, &Never, &|_| {}).unwrap();
        let rules: Vec<&str> = rep.diagnostics.iter().map(|d| d.rule.as_str()).collect();
        assert!(rules.contains(&"steps-reordered"), "{rules:?}");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);

        // Without --changed: every covered test.
        let args = CheckArgs { changed: None, no_run: true, json: true, ..Default::default() };
        let rep = check_at(&r, &args, &Never, &|_| {}).unwrap();
        assert!(rep.base.is_none());
        assert_eq!(rep.tests.len(), 2);
        let json = serde_json::to_value(&rep).unwrap();
        assert_eq!(json["ran"], false);
        assert_eq!(json["tests"][0]["passed"], serde_json::Value::Null);
    }
}
