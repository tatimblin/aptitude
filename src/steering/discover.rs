//! Discovery of steering locations in a repo (skills, for now).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A skill directory (one containing a `SKILL.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDir {
    /// Skill name: the `name:` frontmatter field, else the directory name.
    pub name: String,
    /// Repo-relative skill directory.
    pub dir: PathBuf,
    /// Repo-relative path of the skill's `SKILL.md`.
    pub skill_md: PathBuf,
}

/// Find every skill under the repo at `root`, sorted by `dir`.
///
/// Stub: currently returns no skills.
pub fn skills(root: &Path) -> anyhow::Result<Vec<SkillDir>> {
    let _ = root;
    Ok(Vec::new())
}
