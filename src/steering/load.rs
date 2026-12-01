//! Building the steering model: discover sources, assign load rules, parse items, assign
//! stable IDs, count tokens and resolve references.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::cost::tokens;
use super::discover::{self, SkillDir};
use super::markdown;
use super::model::{fnv1a32, Item, Load, Source, SourceKind, SteeringModel};
use super::refs::{Resolver, SourceCtx};
use super::SteeringConfig;

/// Directory names never descended into: VCS data, dependencies and build output. Dot
/// directories other than `.claude` (`.venv`, `.next`, `.turbo`, `.cache`, ...) are skipped
/// separately.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    "venv",
    "vendor",
    "dist",
    "coverage",
];

/// Repo-relative path as a `/`-separated string.
pub(crate) fn rel_str(p: &Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether the walk should skip the directory at repo-relative `rel` (named `name`).
pub(crate) fn skip_dir(rel: &Path, name: &str) -> bool {
    if SKIP_DIRS.contains(&name) {
        return true;
    }
    if name.starts_with('.') && name != ".claude" {
        return true;
    }
    rel == Path::new(".claude/worktrees")
}

fn compile_globs(globs: &[String]) -> Vec<glob::Pattern> {
    globs
        .iter()
        .filter_map(|g| glob::Pattern::new(g.trim_end_matches('/')).ok())
        .collect()
}

/// A path is excluded when it, or any ancestor directory, matches an exclude glob.
fn excluded(rel: &Path, excludes: &[glob::Pattern]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    let mut p = Some(rel);
    while let Some(cur) = p {
        if cur.as_os_str().is_empty() {
            break;
        }
        let s = rel_str(cur);
        if excludes.iter().any(|g| g.matches(&s)) {
            return true;
        }
        p = cur.parent();
    }
    false
}

/// A discovered source before parsing.
#[derive(Debug, Clone)]
struct Found {
    kind: SourceKind,
    /// Owning skill (name, dir) for skill sources.
    skill: Option<(String, PathBuf)>,
    /// Added through `steering.include`.
    included: bool,
}

fn is_markdown(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

fn discover_sources(
    root: &Path,
    cfg: &SteeringConfig,
    skills: &[SkillDir],
) -> anyhow::Result<BTreeMap<PathBuf, Found>> {
    let excludes = compile_globs(&cfg.exclude);
    let mut found: BTreeMap<PathBuf, Found> = BTreeMap::new();
    let plain = |kind| Found {
        kind,
        skill: None,
        included: false,
    };

    let walker = walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 || !e.file_type().is_dir() {
                return true;
            }
            let rel = e.path().strip_prefix(root).unwrap_or(e.path());
            !skip_dir(rel, &e.file_name().to_string_lossy()) && !excluded(rel, &excludes)
        });
    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root)?.to_path_buf();
        let name = entry.file_name().to_string_lossy();
        let rs = rel_str(&rel);
        let kind = match name.as_ref() {
            "CLAUDE.md" | "CLAUDE.local.md" => Some(SourceKind::ClaudeMd),
            "AGENTS.md" => Some(SourceKind::AgentsMd),
            _ if rs.starts_with(".claude/rules/") && is_markdown(&rel) => {
                Some(SourceKind::ClaudeRules)
            }
            _ if rs == ".claude/settings.json" || rs == ".claude/settings.local.json" => {
                Some(SourceKind::Settings)
            }
            _ => None,
        };
        if let Some(kind) = kind {
            found.entry(rel).or_insert(plain(kind));
        }
    }

    for skill in skills {
        let skill_ref = Some((skill.name.clone(), skill.dir.clone()));
        found.insert(
            skill.skill_md.clone(),
            Found {
                kind: SourceKind::Skill,
                skill: skill_ref.clone(),
                included: false,
            },
        );
        let abs = root.join(&skill.dir);
        let walker = walkdir::WalkDir::new(&abs)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0
                    || !e.file_type().is_dir()
                    || !skip_dir(Path::new(""), &e.file_name().to_string_lossy())
            });
        for entry in walker.filter_map(Result::ok) {
            if !entry.file_type().is_file() {
                continue;
            }
            let in_skill = entry.path().strip_prefix(&abs)?;
            let rel = skill.dir.join(in_skill);
            let name = entry.file_name().to_string_lossy();
            let top_skill_md = name == "SKILL.md" && in_skill.parent() == Some(Path::new(""));
            if top_skill_md
                || matches!(name.as_ref(), "CLAUDE.md" | "CLAUDE.local.md" | "AGENTS.md")
            {
                continue;
            }
            // Every other file of the skill (references, scripts, assets) is a SkillFile;
            // only markdown files get items.
            if name.starts_with('.') {
                continue;
            }
            found.entry(rel).or_insert(Found {
                kind: SourceKind::SkillFile,
                skill: skill_ref.clone(),
                included: false,
            });
        }
    }

    for pattern in &cfg.include {
        let full = root.join(pattern);
        let Ok(paths) = glob::glob(&full.to_string_lossy()) else {
            continue;
        };
        for p in paths.filter_map(Result::ok) {
            if !p.is_file() || !is_markdown(&p) {
                continue;
            }
            let rel = p.strip_prefix(root)?.to_path_buf();
            found.entry(rel).or_insert(Found {
                kind: SourceKind::ClaudeMd,
                skill: None,
                included: true,
            });
        }
    }

    found.retain(|rel, _| !excluded(rel, &excludes));
    Ok(found)
}

/// Always-loaded root files come first, then everything else by path.
fn order_key(rel: &Path) -> (u8, PathBuf) {
    let first = matches!(
        rel_str(rel).as_str(),
        "CLAUDE.md" | "CLAUDE.local.md" | ".claude/CLAUDE.md"
    );
    (u8::from(!first), rel.to_path_buf())
}

/// Which root instruction files exist, for the AGENTS.md load rule.
#[derive(Debug, Clone, Copy, Default)]
struct RootFiles {
    /// `CLAUDE.md` at the repo root.
    claude_md: bool,
    /// `.claude/CLAUDE.md`.
    dot_claude_md: bool,
}

/// Load rule of an `AGENTS.md`, verified against Claude Code 2.1.296-2.1.333 session logs
/// (`tests/fixtures/claude-2.1.332/FACTS.md`, section 6): a root `AGENTS.md` is attached to
/// every session's `instructions` when the root has no `CLAUDE.md`, and not at all when it
/// has one (the agent sees it only by reading it). Unverified cases (only
/// `.claude/CLAUDE.md`; nested `AGENTS.md`, never seen as `nested_memory`) stay Unknown.
fn agents_md_load(rel: &Path, root: RootFiles) -> Load {
    let at_root = rel.parent().is_none_or(|p| p.as_os_str().is_empty());
    match (at_root, root.claude_md, root.dot_claude_md) {
        (true, true, _) => Load::OnDemand,
        (true, false, false) => Load::Always,
        _ => Load::Unknown,
    }
}

fn load_for(rel: &Path, f: &Found, fm: Option<&serde_json::Value>, cpt: f64, root: RootFiles) -> Load {
    if f.included {
        return Load::Unknown;
    }
    match f.kind {
        SourceKind::ClaudeMd => {
            let parent = rel.parent().unwrap_or(Path::new(""));
            if parent.as_os_str().is_empty() || parent == Path::new(".claude") {
                Load::Always
            } else {
                Load::OnRead {
                    dir: parent.to_path_buf(),
                }
            }
        }
        SourceKind::ClaudeRules => {
            let globs: Vec<String> = match fm.and_then(|v| v.get("paths")) {
                Some(serde_json::Value::String(s)) => s
                    .split(',')
                    .map(|g| g.trim().to_string())
                    .filter(|g| !g.is_empty())
                    .collect(),
                Some(serde_json::Value::Array(a)) => a
                    .iter()
                    .filter_map(|g| g.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            if globs.is_empty() {
                Load::Always
            } else {
                Load::PathGlob { globs }
            }
        }
        SourceKind::Skill => {
            let field = |k: &str| {
                fm.and_then(|v| v.get(k))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            };
            let name = match field("name") {
                "" => f.skill.as_ref().map(|s| s.0.as_str()).unwrap_or(""),
                n => n,
            };
            let listed = format!("{name}{}", field("description"));
            Load::OnInvoke {
                listed_tokens: tokens(&listed, cpt),
            }
        }
        SourceKind::SkillFile => Load::OnDemand,
        SourceKind::AgentsMd => agents_md_load(rel, root),
        SourceKind::Settings => Load::Unknown,
    }
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Build the items of one markdown source, with IDs unique within the source.
pub(crate) fn items_for(
    rel: &Path,
    doc: &markdown::Doc,
    resolver: &mut Resolver,
    skill_dir: Option<&Path>,
    cpt: f64,
) -> Vec<Item> {
    let path = rel_str(rel);
    let ctx = SourceCtx {
        path: rel,
        skill_dir,
    };
    let mut seen: HashMap<(String, u32), u32> = HashMap::new();
    let mut items: Vec<Item> = doc.blocks
        .iter()
        .map(|b| {
            let text = b.text();
            let slugs = b
                .section
                .iter()
                .map(|s| slug(s))
                .collect::<Vec<_>>()
                .join("/");
            let hash = fnv1a32(normalize(&text).as_bytes());
            let n = seen.entry((slugs.clone(), hash)).or_insert(0);
            *n += 1;
            let ordinal = if *n == 1 {
                String::new()
            } else {
                format!(".{n}")
            };
            Item {
                id: format!("{path}#{slugs}/{hash:08x}{ordinal}"),
                source: rel.to_path_buf(),
                lines: (b.start, b.end),
                kind: b.kind,
                section: b.section.clone(),
                tokens: tokens(&text, cpt),
                refs: resolver.refs(b, &ctx),
                text,
            }
        })
        .collect();
    super::layout::apply(&doc.blocks, &mut items, resolver, &ctx);
    items
}

/// See [`super::build`].
pub fn build(root: &Path, cfg: &SteeringConfig) -> anyhow::Result<SteeringModel> {
    let cpt = cfg.chars_per_token;
    let skills = discover::skills(root)?;
    let found = discover_sources(root, cfg, &skills)?;
    let names: BTreeSet<String> = skills.iter().map(|s| s.name.clone()).collect();
    let dirs = skills.iter().map(|s| s.dir.clone()).collect();
    let mut resolver = Resolver::new(root, names, dirs);

    let root_files = RootFiles {
        claude_md: root.join("CLAUDE.md").is_file(),
        dot_claude_md: root.join(".claude/CLAUDE.md").is_file(),
    };
    let mut ordered: Vec<(PathBuf, Found)> = found.into_iter().collect();
    ordered.sort_by_key(|(p, _)| order_key(p));

    let mut sources = Vec::new();
    let mut items = Vec::new();
    for (rel, f) in ordered {
        let abs = root.join(&rel);
        let skill = f.skill.as_ref().map(|s| s.0.clone());
        let markdown_file = is_markdown(&rel);
        if f.kind == SourceKind::Settings || !markdown_file {
            let frontmatter = if f.kind == SourceKind::Settings {
                std::fs::read_to_string(&abs)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
            } else {
                None
            };
            let load = load_for(&rel, &f, None, cpt, root_files);
            sources.push(Source {
                path: rel,
                kind: f.kind,
                load,
                tokens: 0,
                frontmatter,
                skill,
            });
            continue;
        }
        let bytes = std::fs::read(&abs)?;
        let content = String::from_utf8_lossy(&bytes);
        let doc = markdown::parse(&content);
        let load = load_for(&rel, &f, doc.frontmatter.as_ref(), cpt, root_files);
        let skill_dir = f.skill.as_ref().map(|s| s.1.as_path());
        items.extend(items_for(&rel, &doc, &mut resolver, skill_dir, cpt));
        sources.push(Source {
            path: rel,
            kind: f.kind,
            load,
            tokens: tokens(&content, cpt),
            frontmatter: doc.frontmatter,
            skill,
        });
    }
    Ok(SteeringModel {
        version: SteeringModel::VERSION,
        root: root.to_path_buf(),
        sources,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Keyboard sounds"), "keyboard-sounds");
        assert_eq!(slug("**Typing** speed!"), "typing-speed");
        assert_eq!(slug("API / v2"), "api-v2");
    }

    #[test]
    fn skip_rules() {
        assert!(skip_dir(Path::new("a/.git"), ".git"));
        assert!(skip_dir(Path::new("node_modules"), "node_modules"));
        assert!(skip_dir(Path::new(".github"), ".github"));
        assert!(!skip_dir(Path::new(".claude"), ".claude"));
        assert!(skip_dir(Path::new(".claude/worktrees"), "worktrees"));
        assert!(!skip_dir(Path::new("worktrees"), "worktrees"));
        for heavy in [
            "venv", ".venv", "vendor", "dist", ".next", ".turbo", "coverage", ".cache",
        ] {
            assert!(skip_dir(&Path::new("pkg").join(heavy), heavy), "{heavy}");
        }
        assert!(!skip_dir(Path::new("src"), "src"));
        assert!(!skip_dir(Path::new("build"), "build"));
    }

    #[test]
    fn agents_md_loads_only_without_claude_md() {
        let r = |claude_md, dot_claude_md| RootFiles { claude_md, dot_claude_md };
        let root = Path::new("AGENTS.md");
        assert_eq!(agents_md_load(root, r(false, false)), Load::Always);
        assert_eq!(agents_md_load(root, r(true, false)), Load::OnDemand);
        assert_eq!(agents_md_load(root, r(true, true)), Load::OnDemand);
        assert_eq!(agents_md_load(root, r(false, true)), Load::Unknown, "not verified");
        assert_eq!(agents_md_load(Path::new("pkg/AGENTS.md"), r(false, false)), Load::Unknown);
    }

    #[test]
    fn exclusion_matches_ancestors() {
        let ex = compile_globs(&["vendor".into(), "docs/*.md".into()]);
        assert!(excluded(Path::new("vendor/x/CLAUDE.md"), &ex));
        assert!(excluded(Path::new("docs/a.md"), &ex));
        assert!(!excluded(Path::new("src/CLAUDE.md"), &ex));
    }
}
