//! `aptitude model`: print the steering model.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::lint::LintConfig;
use crate::steering::{self, Load, Source, SourceKind, SteeringModel};

/// Arguments of `aptitude model`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ModelArgs {
    /// Repo root to build the model for (default: the enclosing git repo, else the current
    /// directory)
    pub path: Option<PathBuf>,

    /// Print the model as JSON (the versioned format in docs/design/steering-lint.md)
    #[arg(long)]
    pub json: bool,

    /// List every source file (path, kind, load, tokens, items) instead of the summary
    #[arg(long)]
    pub files: bool,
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
    let model = steering::build(&root, &super::steering_config(&root, &config.steering))?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&model)?);
    } else if args.files {
        print!("{}", render_files(&model));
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

/// A column-aligned table: the first `left` columns left-aligned, the rest right-aligned,
/// each line prefixed with `indent`.
fn table(rows: &[Vec<String>], left: usize, indent: &str) -> String {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut w = vec![0usize; n];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    for r in rows {
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i < left {
                    format!("{c:<0$}", w[i])
                } else {
                    format!("{c:>0$}", w[i])
                }
            })
            .collect();
        out.push_str(indent);
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

/// `path  kind  load  tokens` rows (with header) for `sources`.
fn source_rows(sources: &[&Source]) -> Vec<Vec<String>> {
    let mut rows = vec![["path", "kind", "load", "tokens"]
        .map(String::from)
        .to_vec()];
    rows.extend(sources.iter().map(|s| {
        vec![
            s.path.display().to_string(),
            kind_str(s.kind).into(),
            load_str(&s.load),
            s.tokens.to_string(),
        ]
    }));
    rows
}

fn is_md(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

fn is_skill(k: SourceKind) -> bool {
    matches!(k, SourceKind::Skill | SourceKind::SkillFile)
}

/// The always-loaded total line: always-loaded sources plus skill listings.
fn totals(model: &SteeringModel) -> String {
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
    format!(
        "always loaded: {} tokens ({} from always-loaded files, {} from skill listings)\n",
        sources + listings,
        sources,
        listings
    )
}

/// Per-skill totals for the summary view.
#[derive(Default)]
struct SkillRow {
    listing: u32,
    body: u32,
    md_files: u32,
    md_tokens: u32,
    other_files: u32,
}

/// Default text rendering, a summary: (a) always-loaded sources, (b) one line per skill
/// (listing and body tokens, on-demand markdown files and their tokens, other files),
/// (c) every other source, (d) the always-loaded total. `--files` uses [`render_files`].
pub fn render_text(model: &SteeringModel) -> String {
    let mut out = String::new();

    let always: Vec<&Source> = model
        .sources
        .iter()
        .filter(|s| s.load == Load::Always)
        .collect();
    out.push_str(&format!("always loaded ({} files)\n", always.len()));
    if !always.is_empty() {
        out.push_str(&table(&source_rows(&always), 3, "  "));
    }

    let mut skills: BTreeMap<String, SkillRow> = BTreeMap::new();
    for s in model
        .sources
        .iter()
        .filter(|s| is_skill(s.kind) && s.load != Load::Always)
    {
        let name = s
            .skill
            .clone()
            .unwrap_or_else(|| s.path.display().to_string());
        let row = skills.entry(name).or_default();
        match (s.kind, &s.load) {
            (SourceKind::Skill, load) => {
                row.body += s.tokens;
                if let Load::OnInvoke { listed_tokens } = load {
                    row.listing += listed_tokens;
                }
            }
            (_, Load::OnDemand) if is_md(&s.path) => {
                row.md_files += 1;
                row.md_tokens += s.tokens;
            }
            _ => row.other_files += 1,
        }
    }
    out.push_str(&format!("\nskills ({})\n", skills.len()));
    if !skills.is_empty() {
        let mut rows = vec![[
            "skill",
            "listing",
            "body",
            "md files",
            "md tokens",
            "other files",
        ]
        .map(String::from)
        .to_vec()];
        rows.extend(skills.iter().map(|(name, r)| {
            vec![
                name.clone(),
                r.listing.to_string(),
                r.body.to_string(),
                r.md_files.to_string(),
                r.md_tokens.to_string(),
                r.other_files.to_string(),
            ]
        }));
        out.push_str(&table(&rows, 1, "  "));
    }

    let other: Vec<&Source> = model
        .sources
        .iter()
        .filter(|s| s.load != Load::Always && !is_skill(s.kind))
        .collect();
    if !other.is_empty() {
        out.push_str(&format!("\nother ({} files)\n", other.len()));
        out.push_str(&table(&source_rows(&other), 3, "  "));
    }

    out.push('\n');
    out.push_str(&totals(model));
    out
}

/// `--files` rendering: one line per source (`path  kind  load  tokens  items`), then the
/// always-loaded total.
pub fn render_files(model: &SteeringModel) -> String {
    let mut rows = vec![["path", "kind", "load", "tokens", "items"]
        .map(String::from)
        .to_vec()];
    rows.extend(model.sources.iter().map(|s| {
        let items = model.items.iter().filter(|i| i.source == s.path).count();
        vec![
            s.path.display().to_string(),
            kind_str(s.kind).to_string(),
            load_str(&s.load),
            s.tokens.to_string(),
            items.to_string(),
        ]
    }));
    let mut out = table(&rows, 3, "");
    out.push('\n');
    out.push_str(&totals(model));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(path: &str, kind: SourceKind, load: Load, tokens: u32, skill: Option<&str>) -> Source {
        Source {
            path: path.into(),
            kind,
            load,
            tokens,
            frontmatter: None,
            skill: skill.map(String::from),
        }
    }

    fn model() -> SteeringModel {
        let on_invoke = |n| Load::OnInvoke { listed_tokens: n };
        let (sk, sf) = (SourceKind::Skill, SourceKind::SkillFile);
        SteeringModel {
            version: 1,
            root: "/r".into(),
            sources: vec![
                src("CLAUDE.md", SourceKind::ClaudeMd, Load::Always, 120, None),
                src(
                    "db/CLAUDE.md",
                    SourceKind::ClaudeMd,
                    Load::OnRead { dir: "db".into() },
                    30,
                    None,
                ),
                src(
                    ".claude/settings.json",
                    SourceKind::Settings,
                    Load::Unknown,
                    0,
                    None,
                ),
                src("skills/b/SKILL.md", sk, on_invoke(40), 900, Some("b")),
                src(
                    "skills/b/references/x.md",
                    sf,
                    Load::OnDemand,
                    200,
                    Some("b"),
                ),
                src(
                    "skills/b/references/y.md",
                    sf,
                    Load::OnDemand,
                    50,
                    Some("b"),
                ),
                src("skills/b/assets/k.wav", sf, Load::OnDemand, 0, Some("b")),
                src("skills/b/scripts/run.sh", sf, Load::OnDemand, 0, Some("b")),
                src("skills/a/SKILL.md", sk, on_invoke(25), 300, Some("a")),
            ],
            items: vec![],
        }
    }

    #[test]
    fn summary_groups_skills() {
        let text = render_text(&model());
        let want = "\
always loaded (1 files)
  path       kind       load    tokens
  CLAUDE.md  claude_md  always     120

skills (2)
  skill  listing  body  md files  md tokens  other files
  a           25   300         0          0            0
  b           40   900         2        250            2

other (2 files)
  path                   kind       load         tokens
  db/CLAUDE.md           claude_md  on_read db/      30
  .claude/settings.json  settings   unknown           0

always loaded: 185 tokens (120 from always-loaded files, 65 from skill listings)
";
        assert_eq!(text, want, "\n{text}");
    }

    #[test]
    fn files_lists_every_source() {
        let text = render_files(&model());
        assert_eq!(text.lines().count(), 1 + 9 + 2);
        assert!(text.starts_with("path "));
        assert!(text.contains("skills/b/assets/k.wav"));
        assert!(text.ends_with("65 from skill listings)\n"));
    }
}
