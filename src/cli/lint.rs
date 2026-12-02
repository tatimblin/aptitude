//! `aptitude lint`: static and cost rules over the steering model.

use std::path::{Path, PathBuf};

use crate::lint::{engine, output, LintConfig, LintResult};

/// Arguments of `aptitude lint`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct LintArgs {
    /// Steering files or directories to lint (default: the whole repo)
    pub paths: Vec<PathBuf>,

    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,

    /// Exit non-zero when there are more than this many warnings
    #[arg(long)]
    pub max_warnings: Option<usize>,

    /// Only run these rules (repeatable)
    #[arg(long)]
    pub rule: Vec<String>,

    /// Hook mode: read a PostToolUse hook JSON payload on stdin and lint the written file
    #[arg(long)]
    pub hook: bool,

    /// Compare with the steering at this commit: enables the diff rules (section-removed,
    /// moved-to-reference, steps-reordered). The base is extracted to a temp directory; the
    /// working tree is not touched
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,

    /// With --base: show every finding, not only the ones the base commit does not have
    #[arg(long, requires = "base")]
    pub all: bool,

    /// Add a Claude Code PostToolUse hook that runs `aptitude lint --hook` on steering writes,
    /// to the project's .claude/settings.json (or the user's with --user)
    #[arg(long, conflicts_with = "uninstall_hook")]
    pub install_hook: bool,

    /// Remove the hook added by --install-hook (from the user's settings with --user)
    #[arg(long)]
    pub uninstall_hook: bool,

    /// With --install-hook / --uninstall-hook: use ~/.claude/settings.json
    #[arg(long)]
    pub user: bool,
}

/// Run `aptitude lint`; returns the exit code.
pub fn run(args: &LintArgs) -> anyhow::Result<i32> {
    if args.install_hook {
        return super::hook::run_install(args.user);
    }
    if args.uninstall_hook {
        return super::hook::run_uninstall(args.user);
    }
    if args.user {
        anyhow::bail!("--user goes with --install-hook or --uninstall-hook");
    }
    if args.hook {
        return Ok(super::lint_hook::run());
    }

    let cwd = std::env::current_dir()?;
    let root = lint_root(&args.paths, &cwd);
    let (cfg, cfg_path) = LintConfig::discover(&root)?;
    let scfg = super::steering_config(&root, &cfg.steering);
    let model = crate::steering::build(&root, &scfg)?;
    let coverage = compute_coverage(&root, &model, coverage_on(&cfg, cfg_path.as_deref(), &root, &args.rule));
    let base = match &args.base {
        Some(rev) => Some(crate::lint::diff::build_base(&root, rev, &scfg)?),
        None => None,
    };
    let mut result =
        engine::lint_against(&model, base.as_ref().map(|(_, m)| m), &cfg, cfg_path.as_deref(), coverage.as_ref(), &args.rule)?;
    let keep = relative_paths(&args.paths, &cwd, &root);
    result.retain_paths(&keep);
    if let (Some((tree, base_model)), false) = (&base, args.all) {
        // The base lint runs every rule the head lint does, script rules included.
        let mut before = engine::lint(base_model, &cfg, cfg_path.as_deref(), coverage.as_ref(), &args.rule)?;
        let mut base_model = base_model.clone();
        crate::lint::baseline::remap(&mut base_model, &mut before.diagnostics, &crate::lint::baseline::renames(&root, &tree.sha));
        let diff = crate::lint::diff::match_items(&base_model, &model);
        let (shown, hidden) =
            crate::lint::baseline::subtract(std::mem::take(&mut result.diagnostics), &before.diagnostics, &diff);
        result.diagnostics = shown;
        result.hidden = hidden.len();
    }
    add_open_rates(&root, &model, scfg.chars_per_token, &mut result.diagnostics);

    print!("{}", render(&result, args.json)?);
    Ok(output::exit_code(&result, args.max_warnings))
}

/// To `moved-to-reference` findings, add how often the reference file was opened per
/// invocation of its skill, measured from session logs and the run ledger as `aptitude
/// profile` does. Sessions are read only when there is such a finding; with none for the
/// skill, nothing is added.
pub fn add_open_rates(
    root: &Path,
    model: &crate::steering::SteeringModel,
    chars_per_token: f64,
    diags: &mut [crate::lint::Diagnostic],
) {
    use crate::lint::rules::moved_to_reference::NAME;
    if !diags.iter().any(|d| d.rule == NAME) {
        return;
    }
    let Ok(projects) = crate::profile::session::default_projects_dir() else { return };
    let Ok(skills) = crate::steering::discover::skills(root) else { return };
    let src = crate::profile::collect::Sources {
        projects,
        user: true,
        runs: true,
        sessions_glob: None,
        since: None,
        chars_per_token,
    };
    let (sessions, gathered) = crate::profile::collect::gather(root, &src);
    let ledger = crate::ledger::read(root);
    let ctx = crate::profile::measure::Context { root, model, skills: &skills, ledger: &ledger };
    let profile = crate::profile::measure::measure(&ctx, &sessions, gathered);
    for d in diags.iter_mut().filter(|d| d.rule == NAME) {
        let path = d.path.to_string_lossy().to_string();
        let Some(sf) = profile.skill_files.iter().find(|s| s.files.iter().any(|f| f.path == path)) else { continue };
        if sf.invocations == 0 {
            continue;
        }
        let opened = sf.files.iter().find(|f| f.path == path).map(|f| f.opened).unwrap_or(0);
        d.message.push_str(&format!("; it was opened in {opened}/{} invocations of {}", sf.invocations, sf.skill));
        d.evidence.push(format!("measured from {} sessions (aptitude profile)", profile.sessions.total));
    }
}

/// Render `result` as text, or JSON with `json`.
pub fn render(result: &LintResult, json: bool) -> anyhow::Result<String> {
    Ok(if json { output::render_json(result)? + "\n" } else { output::render_text(result) })
}

/// The directory to lint: the first directory in `paths` if any, else the nearest
/// ancestor of `cwd` containing `.git`, else `cwd`. Canonicalized when possible.
pub fn lint_root(paths: &[PathBuf], cwd: &Path) -> PathBuf {
    let start = paths
        .iter()
        .map(|p| cwd.join(p))
        .find_map(|p| if p.is_dir() { Some(p) } else { p.parent().map(Path::to_path_buf) })
        .unwrap_or_else(|| cwd.to_path_buf());
    project_root(&start)
}

/// The project a path belongs to: the directory of the nearest `.aptitude.yaml` inside the
/// git repo (a sub-project with its own config is its own root), else the git root, else
/// `start`. Linting a subfolder therefore still resolves paths against the whole repo.
pub fn project_root(start: &Path) -> PathBuf {
    let git = repo_root(start);
    let g = git.canonicalize().unwrap_or_else(|_| git.clone());
    let root = crate::config::find_config_file(start)
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .map(|d| d.canonicalize().unwrap_or(d))
        .filter(|d| d.starts_with(&g))
        .unwrap_or(g);
    root.canonicalize().unwrap_or(root)
}

/// The nearest ancestor of `start` (inclusive) containing `.git`, else `start`.
pub fn repo_root(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(start)
        .to_path_buf()
}

/// `paths` (cwd-relative or absolute) as root-relative paths for
/// [`LintResult::retain_paths`]. The root itself (or an ancestor) means "everything", which
/// returns an empty list.
fn relative_paths(paths: &[PathBuf], cwd: &Path, root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        let abs = cwd.join(p);
        let abs = abs.canonicalize().unwrap_or(abs);
        if root.starts_with(&abs) {
            return Vec::new();
        }
        out.push(abs.strip_prefix(root).map(Path::to_path_buf).unwrap_or(abs));
    }
    out
}

/// Is the `coverage` rule enabled (by config, and by `--rule` when given)?
fn coverage_on(cfg: &LintConfig, cfg_path: Option<&Path>, root: &Path, only: &[String]) -> bool {
    const NAME: &str = "coverage";
    if !only.is_empty() {
        return only.iter().any(|r| r == NAME);
    }
    let builtins = crate::lint::rules::builtin().into_iter().map(std::sync::Arc::from).collect();
    let (resolved, _) = engine::resolve(cfg, cfg_path, root, builtins);
    resolved.iter().any(|r| r.rule.name() == NAME)
}

/// Map the repo's aptitude tests onto steering sources (file-level coverage). Any problem
/// discovering or loading tests turns coverage off rather than failing the lint. Tests that
/// fail to load are reported on stderr only when `report` (the `coverage` rule is on).
fn compute_coverage(
    root: &std::path::Path,
    model: &crate::steering::SteeringModel,
    report: bool,
) -> Option<crate::steering::Coverage> {
    let config = crate::config::Config::discover(root).map(|(c, _)| c).unwrap_or_default();
    match crate::experiment::coverage::build(root, &config, model) {
        Ok((coverage, warnings)) => {
            for w in warnings.iter().filter(|_| report) {
                eprintln!("aptitude lint: coverage: {w}");
            }
            Some(coverage)
        }
        Err(e) => {
            if report {
                eprintln!("aptitude lint: coverage unavailable: {e}");
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("sub/inner")).unwrap();
        std::fs::write(repo.join("sub/CLAUDE.md"), "x").unwrap();

        assert_eq!(repo_root(&repo.join("sub/inner")), repo);
        assert_eq!(lint_root(&[], &repo.join("sub")), repo);
        // A subfolder is linted as part of its repo...
        assert_eq!(lint_root(&["inner".into()], &repo.join("sub")), repo);
        // ...unless it has its own `.aptitude.yaml`.
        std::fs::write(repo.join("sub/inner/.aptitude.yaml"), "extends: []\n").unwrap();
        assert_eq!(lint_root(&["inner".into()], &repo.join("sub")), repo.join("sub/inner"));
        assert_eq!(lint_root(&["CLAUDE.md".into()], &repo.join("sub")), repo);

        assert_eq!(
            relative_paths(&["CLAUDE.md".into()], &repo.join("sub"), &repo),
            [PathBuf::from("sub/CLAUDE.md")]
        );
        assert!(relative_paths(&[".".into()], &repo, &repo).is_empty());
    }

    #[test]
    fn render_formats() {
        let r = LintResult::default();
        assert!(render(&r, false).unwrap().contains("0 errors"));
        assert!(render(&r, true).unwrap().contains("rules_run"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn coverage_skips_fixtures_and_stays_quiet_when_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("tests/a/fixture")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "- root rule\n").unwrap();
        std::fs::write(root.join("tests/a/fixture/CLAUDE.md"), "- fixture rule\n").unwrap();
        std::fs::write(
            root.join("tests/a/t.aptitude.yaml"),
            "name: a\nprompt: p\nfixture: ./fixture\ncontext: [CLAUDE.md]\nassertions:\n  - tool: Read\n",
        )
        .unwrap();
        let cfg = LintConfig::default();
        let scfg = crate::cli::steering_config(&root, &cfg.steering);
        let model = crate::steering::build(&root, &scfg).unwrap();
        assert!(model.source(Path::new("CLAUDE.md")).is_some());
        assert!(model.source(Path::new("tests/a/fixture/CLAUDE.md")).is_none(), "a fixture is test data");

        assert!(coverage_on(&cfg, None, &root, &[]));
        assert!(coverage_on(&cfg, None, &root, &["coverage".into()]));
        assert!(!coverage_on(&cfg, None, &root, &["stale-ref".into()]));
        let off: LintConfig = serde_yaml::from_str("rules: { coverage: off }").unwrap();
        assert!(!coverage_on(&off, None, &root, &[]));
    }
}
