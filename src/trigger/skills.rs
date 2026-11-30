//! Minimal skill discovery for `aptitude trigger`.
//!
//! Kept local on purpose: `steering::discover::skills` is being built in parallel and the
//! two will be unified later.

use std::path::{Path, PathBuf};

use anyhow::Context;

/// A skill found in the repo, with what `trigger` needs from its `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerSkill {
    /// `name:` frontmatter field, else the directory name.
    pub name: String,
    /// Absolute skill directory.
    pub dir: PathBuf,
    /// Path of `SKILL.md` relative to the repo root (absolute if outside it).
    pub skill_md: PathBuf,
    /// `description:` frontmatter field (empty if missing).
    pub description: String,
    /// 1-based line of `description:` in `SKILL.md` (0 if missing).
    pub description_line: u32,
    /// The body after the frontmatter.
    pub body: String,
}

/// Find the skills under `root`: `skills/*/SKILL.md` and `.claude/skills/*/SKILL.md`,
/// sorted by name.
pub fn find_skills(root: &Path) -> anyhow::Result<Vec<TriggerSkill>> {
    let mut out = Vec::new();
    for base in [root.join("skills"), root.join(".claude").join("skills")] {
        let Ok(entries) = std::fs::read_dir(&base) else { continue };
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir.join("SKILL.md").is_file() {
                out.push(load_skill(&dir, root)?);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.dir.cmp(&b.dir)));
    Ok(out)
}

/// Load the skill in `dir` (which must contain `SKILL.md`); `skill_md` is made relative
/// to `root` when it is inside it.
pub fn load_skill(dir: &Path, root: &Path) -> anyhow::Result<TriggerSkill> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("Skill directory not found: {}", dir.display()))?;
    let md_path = dir.join("SKILL.md");
    let text = std::fs::read_to_string(&md_path)
        .with_context(|| format!("Failed to read {}", md_path.display()))?;
    let fm = parse_frontmatter(&text);
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let skill_md = md_path.strip_prefix(&root).map(Path::to_path_buf).unwrap_or(md_path.clone());
    let name = match fm.name.filter(|n| !n.is_empty()) {
        Some(n) if valid_name(&n) => n,
        Some(n) => {
            eprintln!(
                "warning: {}: skill name {n:?} is not a valid skill name (lowercase letters, \
                 digits and single hyphens); using the directory name {dir_name:?}",
                skill_md.display()
            );
            dir_name
        }
        None => dir_name,
    };
    Ok(TriggerSkill {
        name,
        dir,
        skill_md,
        description: fm.description.unwrap_or_default(),
        description_line: fm.description_line,
        body: fm.body,
    })
}

/// Is `name` safe to use as a skill name (and so as a path component)?
/// `^[a-z0-9]+(-[a-z0-9]+)*$`: never empty, no `/`, `\`, `.` or `..`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('-').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Frontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub description_line: u32,
    pub body: String,
}

/// Split `SKILL.md` text into frontmatter fields and body.
pub(crate) fn parse_frontmatter(text: &str) -> Frontmatter {
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return Frontmatter { body: text.to_string(), ..Default::default() };
    }
    let Some(end) = lines.iter().skip(1).position(|l| l.trim() == "---").map(|i| i + 1) else {
        return Frontmatter { body: text.to_string(), ..Default::default() };
    };
    let yaml = lines[1..end].join("\n");
    let body = lines[end + 1..].join("\n");
    let description_line = lines[1..end]
        .iter()
        .position(|l| l.starts_with("description:"))
        .map(|i| i as u32 + 2)
        .unwrap_or(0);

    let map: Option<serde_yaml::Mapping> = serde_yaml::from_str(&yaml).ok();
    let get = |key: &str| -> Option<String> {
        if let Some(m) = &map {
            return m.get(key).and_then(|v| v.as_str()).map(|s| s.trim().to_string());
        }
        // Not valid YAML: fall back to a plain `key: value` line.
        lines[1..end].iter().find_map(|l| {
            l.strip_prefix(key)?.strip_prefix(':').map(|v| v.trim().trim_matches('"').to_string())
        })
    };
    Frontmatter { name: get("name"), description: get("description"), description_line, body }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_fields_and_line() {
        let fm = parse_frontmatter("---\nname: x\ndescription: >\n  Does y.\n---\n# Body\n");
        assert_eq!(fm.name.as_deref(), Some("x"));
        assert_eq!(fm.description.as_deref(), Some("Does y."));
        assert_eq!(fm.description_line, 3);
        assert_eq!(fm.body, "# Body");
    }

    #[test]
    fn frontmatter_invalid_yaml_falls_back() {
        let fm = parse_frontmatter("---\nname: x\ndescription: a: b: c\n---\nbody");
        assert_eq!(fm.name.as_deref(), Some("x"));
        assert_eq!(fm.description.as_deref(), Some("a: b: c"));
    }

    #[test]
    fn no_frontmatter() {
        let fm = parse_frontmatter("# Just body");
        assert_eq!(fm.name, None);
        assert_eq!(fm.description_line, 0);
    }

    #[test]
    fn skill_names_are_validated() {
        for ok in ["greeter", "demo-greeter", "pg2", "a-b-c"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "../evil", "a/b", "a\\b", "..", ".", "Greeter", "a--b", "-a", "a-", "a b", "a_b"] {
            assert!(!valid_name(bad), "{bad}");
        }
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("skills/real-name");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: ../../escape\ndescription: d\n---\nbody\n").unwrap();
        let s = load_skill(&skill, dir.path()).unwrap();
        assert_eq!(s.name, "real-name");
        std::fs::write(skill.join("SKILL.md"), "---\nname: fine-name\n---\nbody\n").unwrap();
        assert_eq!(load_skill(&skill, dir.path()).unwrap().name, "fine-name");
    }

    #[test]
    fn finds_both_locations_and_names() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let skills = find_skills(&root).unwrap();
        let names: Vec<_> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["dir-named", "greeter"]);
        let g = &skills[1];
        assert_eq!(g.skill_md, Path::new(".claude/skills/demo-greeter/SKILL.md"));
        assert_eq!(g.description_line, 3);
        assert!(g.description.starts_with("Use when the user asks for a formal greeting"));
    }
}
