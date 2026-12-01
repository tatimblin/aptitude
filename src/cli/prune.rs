//! `aptitude prune`: check whether removing a steering item changes agent behavior.

use std::path::{Path, PathBuf};

/// Arguments of `aptitude prune`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct PruneArgs {
    /// Item to test: `path:line` (e.g. CLAUDE.md:12) or an item ID
    pub target: String,

    /// Runs per variant (overrides `prune.runs` in config)
    #[arg(long)]
    pub runs: Option<u32>,

    /// Model for the agent runs
    #[arg(long)]
    pub model: Option<String>,

    /// Apply the removal when no behavior change is detected (after confirmation)
    #[arg(long)]
    pub apply: bool,

    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,

    /// Run every covering test, not only those with an assertion that overlaps the item
    #[arg(long, conflicts_with = "test")]
    pub all_tests: bool,

    /// Run this test (repeatable); replaces overlap-based selection
    #[arg(long = "test", value_name = "PATH")]
    pub test: Vec<PathBuf>,

    /// Print coverage, selection, per-assertion sensitivity from earlier runs, assertion
    /// overlap and the planned run count; run nothing
    #[arg(long, conflicts_with = "apply")]
    pub dry_run: bool,

    /// Print a test YAML skeleton for the item to stdout (no LLM, no runs)
    #[arg(long, conflicts_with_all = ["apply", "dry_run", "json"])]
    pub suggest_test: bool,
}

/// The repo root for `cwd`: the directory of the nearest `.aptitude.yaml` inside the git
/// repo (so a sub-project with its own config is its own root), else the git root, else
/// `cwd`.
pub fn prune_root(cwd: &Path) -> PathBuf {
    super::lint::project_root(cwd)
}

/// Run `aptitude prune`; returns the exit code.
#[cfg(feature = "yaml")]
pub fn run(args: &PruneArgs) -> anyhow::Result<i32> {
    use std::io::IsTerminal;

    use crate::experiment::prune::{self, ApplyOutcome, LiveRunner, PruneOptions};
    use crate::lint::LintConfig;

    let cwd = std::env::current_dir()?;
    let root = prune_root(&cwd);
    let (cfg, _) = LintConfig::discover(&root)?;
    let config = crate::config::Config::try_discover(&root)?.map(|(c, _)| c).unwrap_or_default();
    let model = crate::steering::build(&root, &super::steering_config(&root, &cfg.steering))?;
    let item = prune::resolve_target(&model, &root, &cwd, &args.target)?;

    let opts = PruneOptions {
        runs: args.runs.unwrap_or(cfg.prune.runs),
        model: args.model.clone(),
        config: config.clone(),
        persist: true,
        selection: selection(args, &root, &cwd)?,
    };
    if args.suggest_test {
        print!("{}", prune::suggest_test(&model, &root, &item.id, &opts.config)?);
        return Ok(0);
    }
    if args.dry_run {
        let plan = prune::plan(&model, &root, &item.id, &opts)?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            print!("{}", prune::render_plan_text(&plan));
        }
        return Ok(0);
    }
    let runner = LiveRunner { config };
    let report = prune::prune(&model, &root, &item.id, &opts, &runner, &|line| eprintln!("  {line}"))?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", prune::render_text(&report));
    }

    if !args.apply {
        return Ok(0);
    }
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut input = stdin.lock();
    let mut err = std::io::stderr();
    match prune::apply(&report, &model, &root, interactive, &mut input, &mut err)? {
        ApplyOutcome::Applied | ApplyOutcome::Declined => Ok(0),
        ApplyOutcome::NotApplicable(msg) => {
            eprintln!("{msg}");
            Ok(0)
        }
        ApplyOutcome::Refused(msg) => {
            eprintln!("{msg}");
            Ok(1)
        }
    }
}

/// The selection from `--all-tests` / `--test` (paths relative to `cwd`, made repo-relative).
#[cfg(feature = "yaml")]
fn selection(args: &PruneArgs, root: &Path, cwd: &Path) -> anyhow::Result<crate::experiment::prune::Selection> {
    use crate::experiment::prune::{repo_relative, Selection};
    if args.all_tests {
        return Ok(Selection::All);
    }
    if args.test.is_empty() {
        return Ok(Selection::Overlap);
    }
    let mut out = Vec::new();
    for p in &args.test {
        if !cwd.join(p).is_file() {
            anyhow::bail!("--test {}: no such file", p.display());
        }
        let rel = repo_relative(root, cwd, p);
        if rel.is_absolute() || rel.starts_with("..") {
            anyhow::bail!("--test {}: not inside {}", p.display(), root.display());
        }
        out.push(rel);
    }
    Ok(Selection::Tests(out))
}

/// Run `aptitude prune`; needs the `yaml` feature (the tests are YAML files).
#[cfg(not(feature = "yaml"))]
pub fn run(args: &PruneArgs) -> anyhow::Result<i32> {
    let _ = args;
    anyhow::bail!("aptitude prune needs the `yaml` feature")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_prefers_nested_config_inside_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("sub/deep")).unwrap();
        assert_eq!(prune_root(&repo.join("sub/deep")), repo);
        std::fs::write(repo.join("sub/.aptitude.yaml"), "").unwrap();
        assert_eq!(prune_root(&repo.join("sub/deep")), repo.join("sub"));
    }
}
