//! The steering model: every steering source in a repo (CLAUDE.md files, `.claude/rules`,
//! skills, AGENTS.md, settings) parsed into items with stable IDs, line ranges, load rules,
//! token costs and resolved references.
//!
//! See `docs/design/steering-lint.md` section 5.1. [`build`] is the single entry point that
//! produces a [`SteeringModel`]; lint rules, `aptitude model` and `aptitude prune` all read it.

pub mod coverage;
pub mod discover;
pub mod model;

use std::path::Path;

use serde::{Deserialize, Serialize};

pub use coverage::{Coverage, TestRef};
pub use discover::SkillDir;
pub use model::{
    fnv1a32, Item, ItemKind, Load, Qualifier, Ref, RefKind, Resolved, Source, SourceKind,
    SteeringModel,
};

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
/// Stub: currently returns an empty model (version 1, no sources, no items).
pub fn build(root: &Path, cfg: &SteeringConfig) -> anyhow::Result<SteeringModel> {
    let _ = cfg;
    Ok(SteeringModel {
        version: SteeringModel::VERSION,
        root: root.to_path_buf(),
        sources: Vec::new(),
        items: Vec::new(),
    })
}
