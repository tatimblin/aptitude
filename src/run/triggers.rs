//! Trigger files as a test kind of `aptitude run`.
//!
//! A trigger file (`tests/<skill>/triggers.yaml` by default, `trigger.prompts` in
//! `.aptitude.yaml`) lists prompts that should and should not invoke a skill. `run` finds them
//! next to the YAML tests, runs each prompt `trigger.runs` times (`--runs` overrides) in a
//! fresh workspace with the skill installed (and, with `trigger.siblings`, every other skill
//! of the repo), and reports the should and should-not rates per skill. A should rate below
//! `trigger.min_should` or a should-not rate above `trigger.max_should_not` fails the run.

use std::path::{Path, PathBuf};

use anyhow::bail;

use crate::config::{Config, TriggerConfig};
use crate::trigger::{self, PromptsLocation, Thresholds, TriggerPlan, TriggerReport, TriggerRunOptions, TriggerSkill};

/// A skill's trigger file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerFile {
    pub skill: TriggerSkill,
    /// Absolute path of the file.
    pub path: PathBuf,
}

/// The repo's skills and where their trigger files live.
#[derive(Debug, Clone)]
pub struct TriggerContext {
    /// Project root.
    pub root: PathBuf,
    /// The project's `.aptitude.yaml`: `trigger:`, and `run.cache_ttl` for the runs.
    pub config: Config,
    pub loc: PromptsLocation,
    /// The repo's skills (fixture skills left out).
    pub skills: Vec<TriggerSkill>,
}

impl TriggerContext {
    /// Load `trigger:` and the skills of the project at `root`.
    pub fn load(root: &Path) -> anyhow::Result<Self> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let config = Config::find(&root)?;
        let model = crate::steering::build(&root, &config.steering_config(&root))?;
        let skills =
            trigger::find_skills(&root)?.into_iter().filter(|s| model.source(&s.skill_md).is_some()).collect();
        let loc = PromptsLocation::from_config(config.file(), &root, &config.trigger.prompts);
        Ok(Self { root, config, loc, skills })
    }

    /// `trigger:` from `.aptitude.yaml`.
    pub fn trigger(&self) -> &TriggerConfig {
        &self.config.trigger
    }

    /// Every trigger file at or under `dir`, in skill-name order.
    pub fn files_under(&self, dir: &Path) -> Vec<TriggerFile> {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        self.skills
            .iter()
            .filter_map(|s| {
                let p = self.loc.existing(s)?;
                let p = p.canonicalize().unwrap_or(p);
                p.starts_with(&dir).then(|| TriggerFile { skill: s.clone(), path: p })
            })
            .collect()
    }

    /// The trigger file at `path`, if `path` is one.
    pub fn file_at(&self, path: &Path) -> Option<TriggerFile> {
        let want = path.canonicalize().ok()?;
        self.files_under(want.parent()?).into_iter().find(|f| f.path == want)
    }

    /// The trigger file of each of `skills` (by name) that has one.
    pub fn files_of(&self, names: &[&str]) -> Vec<TriggerFile> {
        self.files_under(&self.root).into_iter().filter(|f| names.contains(&f.skill.name.as_str())).collect()
    }
}

/// Runs a trigger plan. [`LiveTriggerRunner`] runs the agent; unit tests inject a stub.
pub trait TriggerRunner {
    fn run(&self, plan: &TriggerPlan, opts: &TriggerRunOptions) -> anyhow::Result<TriggerReport>;
}

/// Runs the plan with [`trigger::execute`], printing progress on stderr.
pub struct LiveTriggerRunner;

impl TriggerRunner for LiveTriggerRunner {
    fn run(&self, plan: &TriggerPlan, opts: &TriggerRunOptions) -> anyhow::Result<TriggerReport> {
        use std::io::IsTerminal;
        let tty = std::io::stderr().is_terminal();
        // On a terminal, one line rewritten in place; otherwise only the final count, so
        // logs and CI output get no `\r`.
        let progress = |done: usize, total: usize| match (tty, done == total) {
            (true, last) => {
                eprint!("\r  {done}/{total} trigger runs done");
                if last {
                    eprintln!();
                }
            }
            (false, true) => eprintln!("  {done}/{total} trigger runs done"),
            (false, false) => {}
        };
        trigger::execute(plan, opts, &progress)
    }
}

/// What the CLI adds: `--runs`, `--model`, whether MCP servers may load, and the ledger.
#[derive(Debug, Clone, Default)]
pub struct TriggerSettings {
    pub runs: Option<u32>,
    pub model: Option<String>,
    pub allow_mcp: bool,
    pub ledger: Option<crate::ledger::LedgerTarget>,
}

/// The rates of the trigger files that ran, and whether they stayed within the thresholds.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TriggerOutcome {
    pub report: TriggerReport,
    pub thresholds: Thresholds,
    /// No skill breached a threshold, and every skill completed at least one run.
    pub passed: bool,
}

impl TriggerOutcome {
    /// The trigger report with each skill's breaches.
    pub fn render_text(&self) -> String {
        trigger::render_text(&self.report, &self.thresholds)
    }
}

/// The plan for `files`: prompts loaded, runs per prompt resolved, budget checked.
pub fn plan(ctx: &TriggerContext, files: &[TriggerFile], settings: &TriggerSettings) -> anyhow::Result<TriggerPlan> {
    let runs = settings.runs.unwrap_or(ctx.trigger().runs);
    if runs == 0 {
        bail!("--runs must be at least 1");
    }
    let mut skills = Vec::new();
    for f in files {
        skills.push((f.skill.clone(), trigger::load_file(&f.path)?));
    }
    Ok(TriggerPlan { skills, runs })
}

/// How the trigger runs execute: `trigger:` config, CLI settings, and the prompt-cache TTL
/// env (`run.cache_ttl`). [`trigger::run::Reuse::find`] with these options gives the runs a
/// plan reuses from the ledger.
pub fn run_options(ctx: &TriggerContext, settings: &TriggerSettings) -> anyhow::Result<TriggerRunOptions> {
    Ok(TriggerRunOptions {
        max_turns: ctx.trigger().max_turns,
        model: settings.model.clone(),
        siblings: if ctx.trigger().siblings { ctx.skills.clone() } else { Vec::new() },
        parallel: 0,
        allow_mcp: settings.allow_mcp,
        confirm_runs: ctx.trigger().confirm_runs,
        max_runs: ctx.trigger().max_runs,
        ledger: settings.ledger.clone(),
        reuse: ctx.trigger().reuse,
        env: ctx.config.cache_ttl()?.env(),
    })
}

/// Run the trigger files and judge their rates against the thresholds.
pub fn run(
    ctx: &TriggerContext,
    files: &[TriggerFile],
    settings: &TriggerSettings,
    runner: &dyn TriggerRunner,
) -> anyhow::Result<TriggerOutcome> {
    let thresholds = ctx.trigger().thresholds()?;
    let plan = plan(ctx, files, settings)?;
    let opts = run_options(ctx, settings)?;
    let reuse = trigger::run::Reuse::find(&plan, &opts);
    eprintln!("{}", plan.describe_with(&reuse));
    plan.check_budget_with(ctx.trigger().max_runs, &reuse)?;
    let report = runner.run(&plan, &opts)?;
    let passed = report
        .skills
        .iter()
        .all(|s| s.breaches(&thresholds).is_empty() && (s.should.runs + s.should_not.runs > 0 || s.errors() == 0));
    Ok(TriggerOutcome { report, thresholds, passed })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger::{PromptKind, PromptReport, Rate, SkillReport};
    use std::cell::RefCell;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    /// A repo with skills `greet` (trigger file) and `other` (none), and a fixture skill.
    fn repo(config: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join(".git")).unwrap();
        write(&r.join(".aptitude.yaml"), config);
        write(&r.join(".claude/skills/greet/SKILL.md"), "---\nname: greet\ndescription: Use when greeting.\n---\n\nSay hi.\n");
        write(&r.join(".claude/skills/other/SKILL.md"), "---\nname: other\ndescription: Use for other things.\n---\n");
        write(&r.join("tests/greet/triggers.yaml"), "should: [hi there, greet Ada]\nshould_not: [bye]\n");
        write(&r.join("tests/demo/fixture/.claude/skills/fx/SKILL.md"), "---\nname: fx\n---\n");
        write(&r.join("tests/fx/triggers.yaml"), "should: [x]\n");
        write(&r.join("tests/demo/t.aptitude.yaml"), "name: d\nprompt: p\nfixture: fixture\nassertions: []\n");
        d
    }

    #[test]
    fn discovers_trigger_files() {
        let d = repo("");
        let ctx = TriggerContext::load(d.path()).unwrap();
        let names: Vec<&str> = ctx.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["greet", "other"], "fixture skills are not the repo's");
        let root = d.path().canonicalize().unwrap();
        let files = ctx.files_under(&root);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, root.join("tests/greet/triggers.yaml"));
        assert_eq!(ctx.files_under(&root.join("tests/greet")).len(), 1);
        assert!(ctx.files_under(&root.join("tests/demo")).is_empty());
        assert_eq!(ctx.file_at(&root.join("tests/greet/triggers.yaml")).unwrap().skill.name, "greet");
        assert!(ctx.file_at(&root.join("tests/demo/t.aptitude.yaml")).is_none());
        assert!(ctx.file_at(&root.join("tests/fx/triggers.yaml")).is_none());
        assert_eq!(ctx.files_of(&["greet", "other"]).len(), 1);

        // trigger.prompts moves them.
        let d = repo("trigger: { prompts: \"evals/{skill}.yaml\" }\n");
        write(&d.path().join("evals/other.yaml"), "should: [x]\n");
        let ctx = TriggerContext::load(d.path()).unwrap();
        let files = ctx.files_under(d.path());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].skill.name, "other");
    }

    struct Stub {
        should: Rate,
        should_not: Rate,
        seen: RefCell<Vec<(u32, usize, Option<String>)>>,
    }

    impl TriggerRunner for Stub {
        fn run(&self, plan: &TriggerPlan, opts: &TriggerRunOptions) -> anyhow::Result<TriggerReport> {
            self.seen.borrow_mut().push((plan.runs, opts.siblings.len(), opts.model.clone()));
            let skills = plan
                .skills
                .iter()
                .map(|(s, p)| {
                    let prompt = |kind, rate| PromptReport {
                        kind,
                        prompt: "p".into(),
                        rate,
                        errors: 0,
                        error: None,
                        competitors: Default::default(),
                        confirm_runs: 0,
                    };
                    assert!(!p.is_empty());
                    SkillReport {
                        name: s.name.clone(),
                        skill_md: s.skill_md.clone(),
                        description_line: 3,
                        should: self.should,
                        should_not: self.should_not,
                        prompts: vec![prompt(PromptKind::Should, self.should), prompt(PromptKind::ShouldNot, self.should_not)],
                        tokens: 0,
                        usage: Default::default(),
                        model_id: None,
                        reused: 0,
                        listed: vec![s.name.clone()],
                        builtins_listed: vec![],
                        max_turns_reached: 0,
                    }
                })
                .collect();
            Ok(TriggerReport {
                runs_per_prompt: plan.runs,
                confirm_runs: 0,
                confirm_skipped: 0,
                model: opts.model.clone(),
                with_siblings: !opts.siblings.is_empty(),
                skills,
                tokens: 0,
                usage: Default::default(),
                model_id: None,
                reused: 0,
            })
        }
    }

    fn stub(should: (u32, u32), should_not: (u32, u32)) -> Stub {
        Stub {
            should: Rate { triggered: should.0, runs: should.1 },
            should_not: Rate { triggered: should_not.0, runs: should_not.1 },
            seen: RefCell::new(vec![]),
        }
    }

    #[test]
    fn rates_are_judged_against_thresholds() {
        let d = repo("");
        let ctx = TriggerContext::load(d.path()).unwrap();
        let files = ctx.files_under(d.path());
        let none = TriggerSettings::default();

        // 5/6 should, 0/3 should-not: within the defaults (0.8, 0.2).
        let s = stub((5, 6), (0, 3));
        let o = run(&ctx, &files, &none, &s).unwrap();
        assert!(o.passed, "{o:?}");
        // Defaults: trigger.runs 3, siblings on (both repo skills).
        assert_eq!(s.seen.borrow()[0], (3, 2, None));
        assert!(o.render_text().starts_with("ok  greet"));

        // 4/6 should is below 0.8.
        let o = run(&ctx, &files, &none, &stub((4, 6), (0, 3))).unwrap();
        assert!(!o.passed);
        assert!(o.render_text().contains("below trigger.min_should 0.8"), "{}", o.render_text());
        // 1/3 should-not is above 0.2.
        assert!(!run(&ctx, &files, &none, &stub((6, 6), (1, 3))).unwrap().passed);

        // --runs and --model reach the plan.
        let s = stub((6, 6), (0, 3));
        run(&ctx, &files, &TriggerSettings { runs: Some(1), model: Some("haiku".into()), ..Default::default() }, &s).unwrap();
        assert_eq!(s.seen.borrow()[0], (1, 2, Some("haiku".into())));
        assert!(run(&ctx, &files, &TriggerSettings { runs: Some(0), ..Default::default() }, &s).is_err());
    }

    #[test]
    fn config_sets_thresholds_siblings_and_budget() {
        let d = repo("trigger: { min_should: 0.5, max_should_not: 0.5, siblings: false, max_runs: 9 }\n");
        let ctx = TriggerContext::load(d.path()).unwrap();
        let files = ctx.files_under(d.path());
        let s = stub((4, 6), (1, 3));
        let o = run(&ctx, &files, &TriggerSettings::default(), &s).unwrap();
        assert!(o.passed, "{o:?}");
        assert_eq!(s.seen.borrow()[0].1, 0, "siblings off");
        // 3 prompts × 4 runs = 12 > max_runs 9: refused before running.
        let s = stub((1, 1), (0, 1));
        let e = run(&ctx, &files, &TriggerSettings { runs: Some(4), ..Default::default() }, &s).unwrap_err();
        assert!(e.to_string().contains("the cap is 9"), "{e}");
        assert!(s.seen.borrow().is_empty());

        let d = repo("trigger: { min_should: 8 }\n");
        let ctx = TriggerContext::load(d.path()).unwrap();
        let e = run(&ctx, &ctx.files_under(d.path()), &TriggerSettings::default(), &stub((1, 1), (0, 1))).unwrap_err();
        assert!(e.to_string().contains("between 0 and 1"), "{e}");
    }
}
