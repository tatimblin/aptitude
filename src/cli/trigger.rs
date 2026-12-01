//! `aptitude trigger`: measure how reliably a skill triggers on should / shouldn't prompts.

use std::path::Path;

use anyhow::bail;

use crate::lint::config::LintConfig;
use crate::trigger::{self, TriggerPlan, TriggerRunOptions, TriggerSkill};

/// Arguments of `aptitude trigger`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct TriggerArgs {
    /// Skill name to test
    pub skill: Option<String>,

    /// Test every skill in the repo
    #[arg(long)]
    pub all: bool,

    /// Generate should / shouldn't-trigger prompts for the skill
    #[arg(long, conflicts_with = "from_logs")]
    pub generate: bool,

    /// Draft the prompts file from your real prompts in local Claude Code session logs
    #[arg(long)]
    pub from_logs: bool,

    /// With --from-logs: most sessions to read, newest first
    #[arg(long, default_value_t = trigger::mine::DEFAULT_MAX_SESSIONS, requires = "from_logs")]
    pub max_sessions: usize,

    /// With --from-logs: most prompts per list (should / should_not)
    #[arg(long, default_value_t = trigger::mine::DEFAULT_MAX_PROMPTS, requires = "from_logs")]
    pub max_prompts: usize,

    /// Runs per prompt (overrides `trigger.runs` in config)
    #[arg(long)]
    pub runs: Option<u32>,

    /// Keep sibling skills installed during runs (tests confusion between skills)
    #[arg(long)]
    pub with_siblings: bool,

    /// Spend cap: max total agent runs (overrides `trigger.max_runs` in config)
    #[arg(long)]
    pub max_runs: Option<u32>,

    /// Print results as JSON
    #[arg(long)]
    pub json: bool,

    /// Model for the agent runs
    #[arg(long)]
    pub model: Option<String>,
}

/// Run `aptitude trigger`; returns the exit code (1 if any skill misses a threshold).
pub fn run(args: &TriggerArgs) -> anyhow::Result<i32> {
    let root = std::env::current_dir()?;
    let (cfg, cfg_path) = LintConfig::discover(&root)?;
    // `trigger.prompts` is relative to the config file's directory (else the cwd).
    let loc = trigger::PromptsLocation::from_config(cfg_path.as_deref(), &root, &cfg.trigger.prompts);
    let all = trigger::find_skills(&root)?;

    let selected: Vec<TriggerSkill> = match (&args.skill, args.all) {
        (Some(_), true) => bail!("pass either a skill name or --all, not both"),
        (Some(name), false) => vec![resolve_skill(name, &all, &root)?],
        (None, true) if all.is_empty() => bail!(
            "no skills found under {} (looked in skills/*/SKILL.md and .claude/skills/*/SKILL.md)",
            root.display()
        ),
        (None, true) => all.clone(),
        (None, false) => bail!("name a skill to test, or pass --all"),
    };

    if args.generate {
        return generate(&selected, args, &loc);
    }
    if args.from_logs {
        return from_logs(&selected, args, &loc);
    }

    let runs = args.runs.unwrap_or(cfg.trigger.runs);
    if runs == 0 {
        bail!("--runs must be at least 1");
    }
    let max_runs = args.max_runs.unwrap_or(cfg.trigger.max_runs);
    let mut skills = Vec::new();
    for s in selected {
        let p = trigger::load_prompts(&s, &loc)?;
        skills.push((s, p));
    }
    let plan = TriggerPlan { skills, runs };
    eprintln!("{}", plan.describe());
    plan.check_budget(max_runs)?;

    let opts = TriggerRunOptions {
        max_turns: cfg.trigger.max_turns,
        model: args.model.clone(),
        siblings: if args.with_siblings { all } else { Vec::new() },
        parallel: 0,
        confirm_runs: cfg.trigger.confirm_runs,
        max_runs,
        allow_mcp: crate::config::Config::try_discover(&root)?
            .is_some_and(|(c, _)| c.defaults.mcp == Some(crate::config::McpMode::Allow)),
        ledger: Some(crate::evidence::LedgerTarget {
            root: super::lint::project_root(&root),
            source: "trigger".into(),
        }),
    };
    let progress = |done: usize, total: usize| {
        eprint!("\r  {done}/{total} runs done");
        if done == total {
            eprintln!();
        }
    };
    let report = trigger::execute(&plan, &opts, &progress)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", trigger::render_text(&report));
    }
    Ok(if trigger::to_diagnostics(&report).is_empty() { 0 } else { 1 })
}

/// A skill by name, or by path to a directory holding a `SKILL.md`.
fn resolve_skill(arg: &str, all: &[TriggerSkill], root: &Path) -> anyhow::Result<TriggerSkill> {
    if let Some(s) = all.iter().find(|s| s.name == arg) {
        return Ok(s.clone());
    }
    let dir = Path::new(arg);
    if dir.join("SKILL.md").is_file() {
        return trigger::load_skill(dir, root);
    }
    let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
    bail!(
        "no skill named `{arg}` (found: {})",
        if names.is_empty() { "none".to_string() } else { names.join(", ") }
    )
}

/// `--generate`: draft a prompts file per skill; never overwrite one.
fn generate(skills: &[TriggerSkill], args: &TriggerArgs, loc: &trigger::PromptsLocation) -> anyhow::Result<i32> {
    for s in skills {
        if let (true, Some(path)) = (args.all, loc.existing(s)) {
            eprintln!("skip {}: {} already exists", s.name, path.display());
            continue;
        }
        eprintln!("Drafting prompts for {}…", s.name);
        let written = trigger::generate(s, args.model.as_deref(), loc)?;
        println!("wrote {}", written.path.display());
        if written.dropped > 0 {
            println!(
                "  dropped {} should-prompt(s) that copied {}+ words from the description",
                written.dropped,
                trigger::prompts::ECHO_WORDS
            );
        }
    }
    eprintln!("Review the prompts, then run `aptitude trigger <skill>`.");
    Ok(0)
}

/// `--from-logs`: draft a prompts file per skill from local session logs; never overwrite
/// one. Prints counts and paths only, never other prompts.
fn from_logs(skills: &[TriggerSkill], args: &TriggerArgs, loc: &trigger::PromptsLocation) -> anyhow::Result<i32> {
    use trigger::mine;
    if args.max_prompts == 0 {
        bail!("--max-prompts must be at least 1");
    }
    let mut todo = Vec::new();
    for s in skills {
        if let Some(path) = loc.existing(s) {
            if args.all {
                eprintln!("skip {}: {} already exists", s.name, path.display());
                continue;
            }
            bail!(
                "{} already exists; aptitude never overwrites it. Edit it, or delete it and run \
                 --from-logs again.",
                path.display()
            );
        }
        todo.push(s);
    }
    if todo.is_empty() {
        return Ok(0);
    }
    let projects = mine::default_projects_dir()?;
    eprintln!("Reading local session logs in {}…", projects.display());
    let scan = mine::scan(&projects, args.max_sessions, &mine::temp_prefixes())?;
    eprintln!(
        "Scanned {} sessions ({} excluded as temp/aptitude runs).",
        scan.sessions.len(),
        scan.excluded_temp
    );
    let mut code = 0;
    for s in todo {
        let m = mine::mine(&scan.sessions, s, args.max_prompts);
        eprintln!(
            "{}: {} invocations found; candidates: {} should, {} should_not",
            s.name, m.invocations, m.should_candidates, m.should_not_candidates
        );
        if m.prompts.is_empty() {
            eprintln!(
                "note: no real prompts found for {} in your logs; nothing written. Write \
                 {} by hand, or run `aptitude trigger {} --generate`.",
                s.name,
                loc.path(s).display(),
                s.name
            );
            code = 1;
            continue;
        }
        let path = mine::write_mined(s, &m.prompts, scan.sessions.len(), loc)?;
        println!(
            "wrote {} ({} should, {} should_not)",
            path.display(),
            m.prompts.should.len(),
            m.prompts.should_not.len()
        );
        if m.prompts.should.len() < mine::FEW_SHOULD {
            eprintln!(
                "note: {} has little real usage in your logs (only {} should prompt(s)). Add \
                 should prompts by hand, or draft some with `aptitude trigger {} --generate` \
                 (after moving this file aside).",
                s.name,
                m.prompts.should.len(),
                s.name
            );
        }
    }
    eprintln!("Review the prompts, then run `aptitude trigger <skill>`.");
    Ok(code)
}
