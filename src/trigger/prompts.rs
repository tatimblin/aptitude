//! The trigger prompts file: `tests/<skill>/triggers.yaml` by default, set by
//! `trigger.prompts` in `.aptitude.yaml`. `aptitude run` discovers these files as a test kind.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use super::skills::TriggerSkill;

/// Prompts that should and should not trigger a skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerPrompts {
    /// Requests that should use the skill.
    #[serde(default)]
    pub should: Vec<String>,
    /// Near-miss requests that should not use it.
    #[serde(default)]
    pub should_not: Vec<String>,
}

impl TriggerPrompts {
    /// Total number of prompts.
    pub fn len(&self) -> usize {
        self.should.len() + self.should_not.len()
    }

    /// Whether there are no prompts at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Where prompts files live: `template` (with `{skill}`) resolved against `root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptsLocation {
    /// The directory the template is relative to (the config file's directory).
    pub root: PathBuf,
    /// `trigger.prompts`, e.g. `tests/{skill}/triggers.yaml`.
    pub template: String,
}

impl PromptsLocation {
    /// A location for `template` under `root`.
    pub fn new(root: impl Into<PathBuf>, template: impl Into<String>) -> Self {
        Self { root: root.into(), template: template.into() }
    }

    /// The location set by `trigger.prompts` in the config file at `cfg_path` (relative to
    /// its directory), or relative to `root` without a config file.
    pub fn from_config(cfg_path: Option<&Path>, root: &Path, template: &str) -> Self {
        Self::new(cfg_path.and_then(Path::parent).unwrap_or(root), template)
    }

    /// The prompts file for `skill`.
    pub fn path(&self, skill: &TriggerSkill) -> PathBuf {
        self.root.join(self.template.replace("{skill}", &skill.name))
    }

    /// The prompts file for `skill`, when it exists.
    pub fn existing(&self, skill: &TriggerSkill) -> Option<PathBuf> {
        let p = self.path(skill);
        p.is_file().then_some(p)
    }
}

/// Load a skill's prompts file from `loc`. A missing or empty file is an error.
pub fn load_prompts(skill: &TriggerSkill, loc: &PromptsLocation) -> anyhow::Result<TriggerPrompts> {
    let path = loc.path(skill);
    if !path.is_file() {
        bail!(
            "no prompts for skill `{}`: {} does not exist. Write it as `should: [..]` / \
             `should_not: [..]`.",
            skill.name,
            path.display()
        );
    }
    load_file(&path)
}

/// Load the prompts file at `path`. An empty file is an error.
pub fn load_file(path: &Path) -> anyhow::Result<TriggerPrompts> {
    let text = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let prompts = parse_prompts(&text).with_context(|| format!("Invalid {}", path.display()))?;
    if prompts.is_empty() {
        bail!("{} has no prompts", path.display());
    }
    Ok(prompts)
}

/// Parse the YAML of a prompts file.
pub fn parse_prompts(text: &str) -> anyhow::Result<TriggerPrompts> {
    if text.trim().is_empty() {
        return Ok(TriggerPrompts::default());
    }
    let p: TriggerPrompts = serde_yaml::from_str(text)?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo")
    }

    #[test]
    fn reads_the_configured_location() {
        let root = fixture_root();
        let skill = super::super::skills::load_skill(&root.join(".claude/skills/demo-greeter"), &root).unwrap();
        let loc = PromptsLocation::new(&root, crate::lint::config::DEFAULT_PROMPTS_TEMPLATE);
        assert_eq!(loc.existing(&skill), Some(root.join("tests/greeter/triggers.yaml")));
        let p = load_prompts(&skill, &loc).unwrap();
        assert_eq!(p.should.len(), 2);
        assert_eq!(p.should_not, vec!["Translate \"hello\" into French"]);

        // Another template: the old in-skill file is not a fallback.
        let tmp = tempfile::tempdir().unwrap();
        let loc = PromptsLocation::new(tmp.path(), "t/{skill}/p.yaml");
        assert_eq!(loc.path(&skill), tmp.path().join("t/greeter/p.yaml"));
        assert_eq!(loc.existing(&skill), None);
    }

    #[test]
    fn missing_prompts_file_names_the_path() {
        let root = fixture_root();
        let skill = super::super::skills::load_skill(&root.join("skills/dir-named"), &root).unwrap();
        let loc = PromptsLocation::new(&root, crate::lint::config::DEFAULT_PROMPTS_TEMPLATE);
        let err = load_prompts(&skill, &loc).unwrap_err().to_string();
        assert!(err.contains("tests/dir-named/triggers.yaml"), "{err}");
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(parse_prompts("should: [a]\nshouldnt: [b]\n").is_err());
    }
}
