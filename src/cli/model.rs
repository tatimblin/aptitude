//! `aptitude model`: print the steering model.

use std::path::{Path, PathBuf};

use crate::lint::LintConfig;
use crate::steering::{self, Load, SourceKind, SteeringModel};

/// Arguments of `aptitude model`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ModelArgs {
    /// Repo root to build the model for (default: the enclosing git repo, else the current
    /// directory)
    pub path: Option<PathBuf>,

    /// Print the model as JSON (the versioned format in docs/design/steering-lint.md)
    #[arg(long)]
    pub json: bool,
}

/// The repo root for `start`: the nearest ancestor containing `.git`, else `start` itself.
pub fn repo_root(start: &Path) -> PathBuf {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(&start)
        .to_path_buf()
}

/// Run `aptitude model`; returns the exit code.
pub fn run(args: &ModelArgs) -> anyhow::Result<i32> {
    let root = match &args.path {
        Some(p) => p.canonicalize().unwrap_or_else(|_| p.clone()),
        None => repo_root(&std::env::current_dir()?),
    };
    let (config, _) = LintConfig::discover(&root)?;
    let model = steering::build(&root, &config.steering)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&model)?);
    } else {
        print!("{}", render_text(&model));
    }
    Ok(0)
}

fn kind_str(k: SourceKind) -> &'static str {
    match k {
        SourceKind::ClaudeMd => "claude_md",
        SourceKind::ClaudeRules => "claude_rules",
        SourceKind::Skill => "skill",
        SourceKind::SkillFile => "skill_file",
        SourceKind::AgentsMd => "agents_md",
        SourceKind::Settings => "settings",
    }
}

fn load_str(l: &Load) -> String {
    match l {
        Load::Always => "always".into(),
        Load::OnRead { dir } => format!("on_read {}/", dir.display()),
        Load::PathGlob { globs } => format!("path_glob {}", globs.join(",")),
        Load::OnInvoke { listed_tokens } => format!("on_invoke (listed {listed_tokens})"),
        Load::OnDemand => "on_demand".into(),
        Load::Unknown => "unknown".into(),
    }
}

/// Text rendering: one line per source (`path  kind  load  tokens  items`), then the total
/// of always-loaded tokens (always-loaded sources plus skill listings).
pub fn render_text(model: &SteeringModel) -> String {
    let rows: Vec<[String; 5]> = model
        .sources
        .iter()
        .map(|s| {
            let items = model.items.iter().filter(|i| i.source == s.path).count();
            [
                s.path.display().to_string(),
                kind_str(s.kind).to_string(),
                load_str(&s.load),
                s.tokens.to_string(),
                items.to_string(),
            ]
        })
        .collect();
    let header = ["path", "kind", "load", "tokens", "items"].map(String::from);
    let mut w = [0usize; 5];
    for r in rows.iter().chain(std::iter::once(&header)) {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let fmt = |r: &[String; 5]| {
        format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:>w3$}  {:>w4$}\n",
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
            w0 = w[0],
            w1 = w[1],
            w2 = w[2],
            w3 = w[3],
            w4 = w[4]
        )
    };
    let mut out = fmt(&header);
    for r in &rows {
        out.push_str(&fmt(r));
    }
    let sources: u32 = model
        .sources
        .iter()
        .filter(|s| s.load == Load::Always)
        .map(|s| s.tokens)
        .sum();
    let listings: u32 = model
        .sources
        .iter()
        .filter_map(|s| match s.load {
            Load::OnInvoke { listed_tokens } => Some(listed_tokens),
            _ => None,
        })
        .sum();
    out.push_str(&format!(
        "\nalways loaded: {} tokens ({} from always-loaded files, {} from skill listings)\n",
        sources + listings,
        sources,
        listings
    ));
    out
}
