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

/// Directories (repo-relative) whose `*/SKILL.md` children are skills: a Claude Code
/// project's `.claude/skills` and a skills repo's `skills`.
const SKILL_ROOTS: &[&str] = &[".claude/skills", "skills"];

/// Find every skill under the repo at `root`, sorted by `dir`.
///
/// Skills are `.claude/skills/*/SKILL.md` and (skills-repo layout) `skills/*/SKILL.md`.
pub fn skills(root: &Path) -> anyhow::Result<Vec<SkillDir>> {
    let mut out = Vec::new();
    for base in SKILL_ROOTS {
        let Ok(entries) = std::fs::read_dir(root.join(base)) else { continue };
        for entry in entries.filter_map(Result::ok) {
            let dir_name = entry.file_name().to_string_lossy().to_string();
            if dir_name.starts_with('.') || !entry.path().is_dir() {
                continue;
            }
            let skill_md = entry.path().join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let content = std::fs::read_to_string(&skill_md).unwrap_or_default();
            let name = super::markdown::frontmatter(&content)
                .and_then(|fm| fm.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| dir_name.clone());
            let dir = PathBuf::from(base).join(&dir_name);
            out.push(SkillDir { name, skill_md: dir.join("SKILL.md"), dir });
        }
    }
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(out)
}
