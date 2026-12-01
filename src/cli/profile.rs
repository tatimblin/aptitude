//! `aptitude profile`: measured steering usage from session logs.

use std::path::PathBuf;

use crate::lint::LintConfig;
use crate::profile::collect::{self, Sources};
use crate::profile::measure::{self, Context};
use crate::profile::render::{self, SortKey};
use crate::steering;

/// Arguments of `aptitude profile`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ProfileArgs {
    /// Repo root (default: the enclosing git repo, else the current directory)
    pub path: Option<PathBuf>,

    /// Read these session files (glob) instead of the repo's Claude Code project dirs
    #[arg(long, value_name = "GLOB", conflicts_with = "runs")]
    pub sessions: Option<String>,

    /// Only aptitude runs (ledger, or the fallback scan of aptitude temp sessions)
    #[arg(long)]
    pub runs: bool,

    /// Only the user's sessions (no aptitude runs)
    #[arg(long, conflicts_with = "runs")]
    pub no_runs: bool,

    /// Only logs modified within this long (e.g. 14d, 12h, 2w)
    #[arg(long, value_name = "DURATION")]
    pub since: Option<String>,

    /// Add section 4: per SKILL.md section, whether names it mentions appear in tool calls
    #[arg(long)]
    pub sections: bool,

    /// Row order of every table
    #[arg(long, value_enum, default_value_t = SortKey::Count)]
    pub sort: SortKey,

    /// Keep at most N rows per table
    #[arg(long, value_name = "N")]
    pub top: Option<usize>,

    /// Print the profile as JSON
    #[arg(long)]
    pub json: bool,

    /// Also write a pprof profile (gzipped protobuf) to this file
    #[arg(long, value_name = "FILE")]
    pub pprof: Option<PathBuf>,

    /// Claude Code projects dir (default: ~/.claude/projects)
    #[arg(long, hide = true)]
    pub projects_dir: Option<PathBuf>,
}

/// Run `aptitude profile`; returns the exit code.
pub fn run(args: &ProfileArgs) -> anyhow::Result<i32> {
    let root = match &args.path {
        Some(p) => p.canonicalize().unwrap_or_else(|_| p.clone()),
        None => super::model::repo_root(&std::env::current_dir()?),
    };
    let (config, _) = LintConfig::discover(&root)?;
    let scfg = super::steering_config(&root, &config.steering);
    let model = steering::build(&root, &scfg)?;
    let skills = steering::discover::skills(&root)?;
    let projects = match &args.projects_dir {
        Some(p) => p.clone(),
        None => crate::trigger::mine::default_projects_dir()?,
    };
    let src = Sources {
        projects,
        user: !args.runs,
        runs: !args.no_runs && args.sessions.is_none(),
        sessions_glob: args.sessions.clone(),
        since: args.since.as_deref().map(collect::parse_since).transpose()?,
        chars_per_token: scfg.chars_per_token,
    };
    let names: Vec<String> = skills.iter().map(|s| s.name.clone()).collect();
    let (sessions, gathered) = collect::gather(&root, &src, &names);
    let ledger = crate::ledger::read(&root);
    let ctx = Context { root: &root, model: &model, skills: &skills, ledger: &ledger, sections: args.sections };
    let mut profile = measure::measure(&ctx, &sessions, gathered);
    render::order(&mut profile, args.sort, None);

    // The pprof gets every row; `--top` only trims the printed tables.
    if let Some(out) = &args.pprof {
        crate::profile::pprof::write(&profile, &model, out)?;
        if !args.json {
            eprintln!("wrote {} (try: go tool pprof -top {})", out.display(), out.display());
        }
    }
    render::order(&mut profile, args.sort, args.top);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&profile)?);
    } else {
        print!("{}", render::text(&profile));
    }
    Ok(0)
}
