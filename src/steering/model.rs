//! Types of the steering model (`aptitude model --json`). This is a versioned, public format:
//! field names and enum spellings (snake_case) are part of the contract.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The whole steering of one repo: its sources and the items parsed from them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SteeringModel {
    /// Format version of this model. Always [`SteeringModel::VERSION`] (1).
    pub version: u32,
    /// The repo root the model was built from. Every other path in the model is relative to it.
    pub root: PathBuf,
    /// Every steering file found, in discovery order (root CLAUDE.md first).
    pub sources: Vec<Source>,
    /// Every item of every source, grouped by source in `sources` order, then in line order.
    pub items: Vec<Item>,
}

impl SteeringModel {
    /// Current model format version.
    pub const VERSION: u32 = 1;

    /// The item of source `path` (repo-relative) whose line range contains `line` (1-based).
    /// When ranges nest (e.g. a heading and a bullet), the first match in `items` order wins.
    pub fn item_at(&self, path: &Path, line: u32) -> Option<&Item> {
        self.items
            .iter()
            .find(|i| i.source == path && i.lines.0 <= line && line <= i.lines.1)
    }

    /// The item with this exact ID.
    pub fn item(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    /// The source with this repo-relative path.
    pub fn source(&self, path: &Path) -> Option<&Source> {
        self.sources.iter().find(|s| s.path == path)
    }
}

/// One steering file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    /// Path relative to [`SteeringModel::root`].
    pub path: PathBuf,
    /// What kind of steering file this is.
    pub kind: SourceKind,
    /// When the agent loads this file into context.
    pub load: Load,
    /// Estimated token cost of the whole file when loaded.
    pub tokens: u32,
    /// Parsed YAML frontmatter (e.g. a skill's `name`/`description`), as JSON. `None` if the
    /// file has no frontmatter.
    pub frontmatter: Option<serde_json::Value>,
    /// Owning skill name, for [`SourceKind::Skill`] and [`SourceKind::SkillFile`]; `None`
    /// otherwise.
    pub skill: Option<String>,
}

/// The kind of a steering source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A `CLAUDE.md` (root, nested, `.claude/CLAUDE.md`, or `CLAUDE.local.md`).
    ClaudeMd,
    /// A file under `.claude/rules/`.
    ClaudeRules,
    /// A skill's `SKILL.md`.
    Skill,
    /// Any other file inside a skill directory (references, scripts, assets).
    SkillFile,
    /// An `AGENTS.md`.
    AgentsMd,
    /// A `.claude/settings*.json` (permissions, hooks).
    Settings,
}

/// When a source is loaded into the agent's context. Serialized with tag `"when"`, e.g.
/// `{"when": "on_read", "dir": "db"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "when", rename_all = "snake_case")]
pub enum Load {
    /// At session start, every session.
    Always,
    /// When the agent reads a file inside `dir` (repo-relative), e.g. a nested CLAUDE.md.
    OnRead {
        /// Repo-relative directory whose reads trigger the load.
        dir: PathBuf,
    },
    /// When the agent touches a file matching one of `globs` (`.claude/rules` with `paths:`).
    PathGlob {
        /// Repo-relative globs from the source's frontmatter.
        globs: Vec<String>,
    },
    /// The body loads when the skill is invoked; only the listing (name + description) is
    /// always in context.
    OnInvoke {
        /// Token cost of the always-loaded listing entry.
        listed_tokens: u32,
    },
    /// Only when the agent explicitly reads it (e.g. a skill reference file).
    OnDemand,
    /// Load behavior not known for this source.
    Unknown,
}

/// One unit of steering: a heading, bullet, paragraph, code block, table or frontmatter.
///
/// `lines` are 1-based and inclusive. An item includes its list continuation lines and any
/// fences nested inside it, and excludes trailing blank lines.
///
/// `id` format: `<path>#<heading-slug-path>/<fnv1a-32 as 8 lowercase hex>[.<n>]`, where the
/// hash is [`fnv1a32`] of the item's normalized text and `.<n>` is an ordinal (2, 3, ...)
/// added only when identical normalized text repeats within the same section. IDs survive
/// lines moving; renaming a heading changes the IDs of every item beneath it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// Stable ID (format above).
    pub id: String,
    /// Repo-relative path of the owning source.
    pub source: PathBuf,
    /// 1-based inclusive `(start, end)` line range, serialized as `[start, end]`.
    pub lines: (u32, u32),
    /// What kind of markdown block this is.
    pub kind: ItemKind,
    /// Heading titles enclosing this item, outermost first (empty at top level).
    pub section: Vec<String>,
    /// The item's raw source text (all lines of the range, without trailing blank lines).
    pub text: String,
    /// Estimated token cost of `text`.
    pub tokens: u32,
    /// References found in the text.
    pub refs: Vec<Ref>,
}

/// The kind of an [`Item`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// A markdown heading line.
    Heading,
    /// A list item (with continuation lines).
    Bullet,
    /// A paragraph.
    Paragraph,
    /// A fenced or indented code block.
    Code,
    /// A markdown table.
    Table,
    /// The YAML frontmatter block.
    Frontmatter,
}

/// A thing an item mentions that can be checked against the repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref {
    /// What kind of thing is referenced.
    pub kind: RefKind,
    /// The referenced value as written, without its qualifier prefix (e.g. `scripts/x.sh`,
    /// `build`, `pnpm`).
    pub value: String,
    /// 1-based line in the source file where the reference appears.
    pub line: u32,
    /// True if the reference appears inside a fenced code block.
    pub in_fence: bool,
    /// The base the value is relative to, if it was written with one.
    pub qualifier: Option<Qualifier>,
    /// Whether the reference was found in the repo.
    pub resolved: Resolved,
}

/// The kind of a [`Ref`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    /// A file or directory path.
    Path,
    /// An executable script invoked by path.
    Script,
    /// A `make <target>`.
    MakeTarget,
    /// An `npm/pnpm/yarn run <script>` (package.json script).
    NpmScript,
    /// A skill name.
    Skill,
    /// A URL.
    Url,
    /// A shell command name (first word of a command).
    Command,
}

/// The base a [`Ref`] value is relative to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Qualifier {
    /// `$SKILL_DIR` / `${CLAUDE_SKILL_DIR}`: the owning skill's directory.
    SkillDir,
    /// `${CLAUDE_PLUGIN_ROOT}`: the plugin root.
    PluginRoot,
    /// `~`: the user's home directory.
    Home,
    /// `/cmd`: a slash command.
    SlashCommand,
}

/// Resolution status of a [`Ref`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolved {
    /// Found in the repo (or environment).
    Exists,
    /// Checked and not found.
    Missing,
    /// Could not be checked (e.g. a URL, a home-relative path, an unknown base).
    Unknown,
}

/// 32-bit FNV-1a hash. Stable across platforms and releases; used for item IDs.
pub fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in bytes {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a32_known_vectors() {
        assert_eq!(fnv1a32(b""), 0x811c9dc5);
        assert_eq!(fnv1a32(b"a"), 0xe40c292c);
    }

    fn item(id: &str, source: &str, lines: (u32, u32)) -> Item {
        Item {
            id: id.into(),
            source: source.into(),
            lines,
            kind: ItemKind::Bullet,
            section: vec![],
            text: String::new(),
            tokens: 0,
            refs: vec![],
        }
    }

    #[test]
    fn lookups() {
        let m = SteeringModel {
            version: 1,
            root: "/r".into(),
            sources: vec![],
            items: vec![item("a", "CLAUDE.md", (3, 5)), item("b", "db/CLAUDE.md", (3, 3))],
        };
        assert_eq!(m.item_at(Path::new("CLAUDE.md"), 4).unwrap().id, "a");
        assert_eq!(m.item_at(Path::new("db/CLAUDE.md"), 3).unwrap().id, "b");
        assert!(m.item_at(Path::new("CLAUDE.md"), 6).is_none());
        assert_eq!(m.item("b").unwrap().source, Path::new("db/CLAUDE.md"));
        assert!(m.source(Path::new("CLAUDE.md")).is_none());
    }

    #[test]
    fn load_serializes_with_when_tag() {
        let v = serde_json::to_value(Load::OnRead { dir: "db".into() }).unwrap();
        assert_eq!(v, serde_json::json!({"when": "on_read", "dir": "db"}));
        let v = serde_json::to_value(Load::Always).unwrap();
        assert_eq!(v, serde_json::json!({"when": "always"}));
    }
}
