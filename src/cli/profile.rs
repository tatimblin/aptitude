//! `aptitude profile`: what steering costs (static view) and, from session logs, what the
//! agent actually uses.

use std::path::{Path, PathBuf};

use crate::lint::LintConfig;
use crate::profile::collect::{self, Sources};
use crate::profile::measure::{self, Context};
use crate::profile::render;
use crate::steering;

/// Arguments of `aptitude profile`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ProfileArgs {
    /// Repo root (default: the enclosing git repo, else the current directory)
    pub path: Option<PathBuf>,

    /// Read these session files (glob) instead of the repo's Claude Code project dirs
    #[arg(long, value_name = "GLOB", conflicts_with = "runs")]
    pub sessions: Option<String>,

    /// Only aptitude runs (ledger, or the fallback scan)
    #[arg(long)]
    pub runs: bool,

    /// Only logs modified within this long (e.g. 14d, 12h, 2w)
    #[arg(long, value_name = "DURATION")]
    pub since: Option<String>,

    /// List every steering file (path, kind, load, tokens, items, and use when measured)
    #[arg(long)]
    pub files: bool,

    /// Print the profile summary as JSON
    #[arg(long)]
    pub json: bool,

    /// Also scan every other project's session logs for invocations of this repo's skills
    /// (installed or symlinked): skill invocations and skill-file opens only, counted in
    /// aggregate; no prompt text is kept or printed
    #[arg(long)]
    pub installed: bool,

    /// With --installed: name the projects
    #[arg(long, requires = "installed")]
    pub show_projects: bool,

    /// Also write a pprof profile (gzipped protobuf) to this file: skill › file › headings ›
    /// item stacks; open with `go tool pprof -http=: FILE` from the repo root
    #[arg(long, value_name = "FILE")]
    pub pprof: Option<PathBuf>,

    /// Claude Code projects dir (default: ~/.claude/projects)
    #[arg(long, hide = true)]
    pub projects_dir: Option<PathBuf>,
}

/// The repo root for `start`: the nearest ancestor containing `.git`, else `start` itself.
pub fn repo_root(start: &Path) -> PathBuf {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    start.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&start).to_path_buf()
}

/// Run `aptitude profile`; returns the exit code.
pub fn run(args: &ProfileArgs) -> anyhow::Result<i32> {
    let root = match &args.path {
        Some(p) => p.canonicalize().unwrap_or_else(|_| p.clone()),
        None => repo_root(&std::env::current_dir()?),
    };
    let (config, _) = LintConfig::discover(&root)?;
    let scfg = super::steering_config(&root, &config.steering);
    let model = steering::build(&root, &scfg)?;
    let skills = steering::discover::skills(&root)?;
    let since = args.since.as_deref().map(collect::parse_since).transpose()?;
    // No home dir means no logs: the static view.
    let projects = match &args.projects_dir {
        Some(p) => Some(p.clone()),
        None => crate::profile::session::default_projects_dir().ok(),
    };
    let (mut sessions, mut gathered) = match projects.clone() {
        Some(projects) => {
            let src = Sources {
                projects,
                user: !args.runs,
                runs: args.sessions.is_none(),
                sessions_glob: args.sessions.clone(),
                since,
                chars_per_token: scfg.chars_per_token,
            };
            collect::gather(&root, &src)
        }
        None => Default::default(),
    };
    if args.installed {
        if let Some(projects) = &projects {
            let (found, summary) =
                collect::installed(projects, &root, &skills, since, args.show_projects, scfg.chars_per_token);
            sessions.extend(found);
            gathered.installed = Some(summary);
        }
    }
    let ledger = crate::ledger::read(&root);
    let ctx = Context { root: &root, model: &model, skills: &skills, ledger: &ledger };
    let profile = measure::measure(&ctx, &sessions, gathered);
    if let Some(out) = &args.pprof {
        crate::profile::pprof::write(&profile, &model, &skills, scfg.chars_per_token, out)?;
        eprintln!("wrote {} (open it from the repo root: go tool pprof -http=: {})", out.display(), out.display());
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&profile)?);
    } else if args.files {
        print!("{}", render::files(&profile, &model));
    } else {
        print!("{}", render::text(&profile));
    }
    Ok(0)
}
