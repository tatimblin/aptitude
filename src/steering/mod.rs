//! The steering model: every steering source in a repo (CLAUDE.md files, `.claude/rules`,
//! skills, AGENTS.md, settings) parsed into items with stable IDs, line ranges, load rules,
//! token costs and resolved references.
//!
//! See `docs/design/steering-lint.md` section 5.1. [`build`] is the single entry point that
//! produces a [`SteeringModel`]; `aptitude lint`, `run` and `profile` all read it.

pub mod cost;
pub mod coverage;
pub mod discover;
mod layout;
pub mod load;
pub mod markdown;
pub mod model;
pub mod refs;
pub mod prescribe;
pub mod shell;

use std::path::Path;

use serde::{Deserialize, Serialize};

pub use coverage::{Coverage, TestRef};
pub use discover::SkillDir;
pub use model::{
    fnv1a32, Item, ItemKind, Load, Qualifier, Ref, RefKind, Resolved, Source, SourceKind,
    SteeringModel,
};

/// True if `text` draws a directory tree (`├──`, `└──`): its fenced entries are claims about
/// the repo's layout, not examples.
pub fn is_layout_tree(text: &str) -> bool {
    layout::is_tree(text)
}

/// A repo-relative path as a `/`-separated string.
pub fn rel_path_str(p: &Path) -> String {
    load::rel_str(p)
}

/// The `steering:` block of `.aptitude.yaml`: which files count as steering and how tokens
/// are estimated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SteeringConfig {
    /// Extra repo-relative globs to treat as steering sources, in addition to the built-in
    /// locations (CLAUDE.md, `.claude/rules/**`, skills, AGENTS.md, settings). Empty = only
    /// built-ins.
    pub include: Vec<String>,
    /// Repo-relative globs to drop from the model even if a built-in location matches them.
    pub exclude: Vec<String>,
    /// Characters per token for the character-based token estimate used when no session
    /// logs are available. Default 4.0. Token counts are `ceil(chars / chars_per_token)`.
    pub chars_per_token: f64,
}

impl Default for SteeringConfig {
    fn default() -> Self {
        Self { include: Vec::new(), exclude: Vec::new(), chars_per_token: 4.0 }
    }
}

/// Build the steering model for the repo rooted at `root` (an absolute or cwd-relative
/// directory). All paths in the returned model are relative to `root`.
///
/// Sources are sorted by path, except that always-loaded root files (`CLAUDE.md`,
/// `CLAUDE.local.md`, `.claude/CLAUDE.md`) come first.
pub fn build(root: &Path, cfg: &SteeringConfig) -> anyhow::Result<SteeringModel> {
    load::build(root, cfg)
}

#[cfg(test)]
mod tests;
