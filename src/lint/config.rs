//! Lint configuration: the lint-related keys of `.aptitude.yaml`. The same file also holds
//! the runner's [`crate::config::Config`] keys, so unknown keys are ignored here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::steering::SteeringConfig;

/// Lint keys of `.aptitude.yaml`. Every field is optional.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LintConfig {
    /// Presets and rule files to enable, in order: `aptitude:facts` or a path (relative to
    /// the config file). Default `["aptitude:facts"]`.
    pub extends: Vec<String>,
    /// Per-rule overrides: rule name → `off`, a severity string (`error`/`warning`/`info`),
    /// or a map with optional `severity` plus rule-specific params.
    pub rules: BTreeMap<String, serde_yaml::Value>,
    /// `prune:` settings for `aptitude run --without`.
    pub prune: PruneConfig,
    /// Which files count as steering.
    pub steering: SteeringConfig,
    /// `trigger:` settings for trigger files in `aptitude run`.
    pub trigger: TriggerConfig,
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            extends: vec!["aptitude:facts".to_string()],
            rules: BTreeMap::new(),
            prune: PruneConfig::default(),
            steering: SteeringConfig::default(),
            trigger: TriggerConfig::default(),
        }
    }
}

/// `prune:` settings, used by `aptitude run --without`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PruneConfig {
    /// Runs per arm (as-is, without context, without the item) unless `--runs` is given.
    /// Default 3.
    pub runs: u32,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self { runs: 3 }
    }
}

/// `trigger:` settings: how `aptitude run` runs trigger prompts files, and the rates a skill
/// must stay within.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    /// Runs per prompt unless `--runs` is given. Default 3.
    pub runs: u32,
    /// Max agent turns per run (`--max-turns`). Default 1: in 14/14 live runs of prompts
    /// that should trigger, the skill fired on the first API call (FACTS.md section 7), and
    /// a second turn only spends tokens on the skill's work.
    pub max_turns: u32,
    /// Reuse ledger runs of an unchanged prompt instead of rerunning it: same skill dir,
    /// sibling frontmatter, prompt text, model and Claude Code version. Default true.
    pub reuse: bool,
    /// Spend cap: max total agent runs per invocation. Default 60.
    pub max_runs: u32,
    /// Where each skill's prompts file lives, relative to the directory of `.aptitude.yaml`
    /// (or the current directory without one). `{skill}` is the skill name. Default
    /// `tests/{skill}/triggers.yaml`, so the prompts live with the tests and do not ship
    /// inside the skill.
    pub prompts: String,
    /// Extra runs for each prompt whose first-pass outcomes disagreed with its expectation.
    /// Default 2; 0 disables.
    pub confirm_runs: u32,
    /// A should-trigger rate below this fails the run. Default 0.8.
    pub min_should: f64,
    /// A should-not-trigger rate above this fails the run. Default 0.2.
    pub max_should_not: f64,
    /// Install every other skill of the repo next to the one under test, so competition
    /// between skills shows up. Default true.
    pub siblings: bool,
}

/// Default for [`TriggerConfig::prompts`].
pub const DEFAULT_PROMPTS_TEMPLATE: &str = "tests/{skill}/triggers.yaml";

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            runs: 3,
            max_turns: 1,
            reuse: true,
            max_runs: 60,
            prompts: DEFAULT_PROMPTS_TEMPLATE.to_string(),
            confirm_runs: 2,
            min_should: 0.8,
            max_should_not: 0.2,
            siblings: true,
        }
    }
}

impl TriggerConfig {
    /// The rate thresholds; an error when either is not a rate in `0..=1`.
    pub fn thresholds(&self) -> anyhow::Result<crate::trigger::Thresholds> {
        for (k, v) in [("min_should", self.min_should), ("max_should_not", self.max_should_not)] {
            if !(0.0..=1.0).contains(&v) {
                anyhow::bail!("trigger.{k} must be a rate between 0 and 1 (got {v})");
            }
        }
        Ok(crate::trigger::Thresholds { min_should: self.min_should, max_should_not: self.max_should_not })
    }
}

impl LintConfig {
    /// Parse the lint keys of the YAML file at `path`. An empty file gives the default.
    pub fn load(path: &Path) -> anyhow::Result<LintConfig> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {:?}", path))?;
        if content.trim().is_empty() {
            return Ok(LintConfig::default());
        }
        serde_yaml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {:?}", path))
    }

    /// Find `.aptitude.yaml` from `start` upward (same search as the runner's config) and
    /// load it. Returns the config and the path of the file found, or the default config and
    /// `None` if there is no file. A file that fails to parse is an error.
    pub fn discover(start: &Path) -> anyhow::Result<(LintConfig, Option<PathBuf>)> {
        match crate::config::find_config_file(start) {
            Some(path) => Ok((Self::load(&path)?, Some(path))),
            None => Ok((LintConfig::default(), None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_alongside_runner_keys() {
        let yaml = r#"
test_pattern: "*.aptitude.yaml"
recursive: true
defaults:
  model: sonnet
extends: [aptitude:facts, ./team-style.yaml]
prune: { runs: 5 }
rules:
  filler: { severity: info, phrases: ["best practices"] }
  emphasis: off
steering: { chars_per_token: 3.5 }
trigger: { max_runs: 10 }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".aptitude.yaml");
        std::fs::write(&path, yaml).unwrap();

        let c = LintConfig::load(&path).unwrap();
        assert_eq!(c.extends, vec!["aptitude:facts", "./team-style.yaml"]);
        assert_eq!(c.prune.runs, 5);
        assert!(c.trigger.siblings && c.trigger.min_should == 0.8 && c.trigger.max_should_not == 0.2);
        assert_eq!(c.rules.len(), 2);
        assert_eq!(c.steering.chars_per_token, 3.5);
        assert_eq!(c.trigger, TriggerConfig { max_runs: 10, ..TriggerConfig::default() });
        assert_eq!(c.trigger.prompts, "tests/{skill}/triggers.yaml");
        assert_eq!(c.trigger.confirm_runs, 2);

        // The runner's config still parses the same file.
        let (rc, _) = crate::config::Config::load(&path).unwrap();
        assert_eq!(rc.defaults.model.as_deref(), Some("sonnet"));

        let (d, found) = LintConfig::discover(dir.path()).unwrap();
        assert_eq!(d, c);
        assert!(found.is_some());
    }

    #[test]
    fn defaults() {
        let c = LintConfig::default();
        assert_eq!(c.extends, vec!["aptitude:facts"]);
        assert_eq!(c.steering.chars_per_token, 4.0);
        assert_eq!(c.prune.runs, 3);
    }
}
