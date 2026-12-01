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
    /// Presets and rule files to enable, in order: `aptitude:facts`, `aptitude:suggested`,
    /// or a path (relative to the config file). Default `["aptitude:facts"]`.
    pub extends: Vec<String>,
    /// Per-rule overrides: rule name → `off`, a severity string (`error`/`warning`/`info`),
    /// or a map with optional `severity` plus rule-specific params.
    pub rules: BTreeMap<String, serde_yaml::Value>,
    /// Token budgets for the `budget` rule.
    pub budget: BudgetConfig,
    /// Settings for `aptitude prune`.
    pub prune: PruneConfig,
    /// Which files count as steering.
    pub steering: SteeringConfig,
    /// Settings for `aptitude trigger`.
    pub trigger: TriggerConfig,
    /// Settings for `aptitude lint --hook`.
    pub hook: HookConfig,
    /// `false` turns off the run ledger (`.aptitude/runs.jsonl`). Default: on.
    pub ledger: Option<bool>,
}

/// Settings for `aptitude lint --hook`. aptitude adds no text of its own: the note is yours.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HookConfig {
    /// Text appended to the hook's stderr whenever it reports findings, e.g. "Check this edit
    /// doesn't contradict other rules in the file". Default: none.
    pub note: Option<String>,
    /// Also print `note` (alone, exit 2) when a steering file is edited with no findings.
    pub note_always: bool,
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            extends: vec!["aptitude:facts".to_string()],
            rules: BTreeMap::new(),
            budget: BudgetConfig::default(),
            prune: PruneConfig::default(),
            steering: SteeringConfig::default(),
            trigger: TriggerConfig::default(),
            hook: HookConfig::default(),
            ledger: None,
        }
    }
}

/// Token budgets. `None` = no limit for that measure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BudgetConfig {
    /// Max total tokens of all always-loaded steering.
    pub always_loaded: Option<u32>,
    /// Max tokens of any single source.
    pub per_file: Option<u32>,
    /// Max tokens of a skill's SKILL.md body.
    pub skill_body: Option<u32>,
    /// Max tokens of a skill's listing entry (name + description).
    pub skill_listing: Option<u32>,
}

/// Settings for `aptitude prune`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PruneConfig {
    /// Runs per variant (with and without the item). Default 3.
    pub runs: u32,
    /// What counts as a behavior change between variants. Default `["assertions"]`.
    pub counts_as_change: Vec<String>,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self { runs: 3, counts_as_change: vec!["assertions".to_string()] }
    }
}

/// Settings for `aptitude trigger` (skill trigger-rate experiments).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    /// Runs per prompt. Default 3.
    pub runs: u32,
    /// Max agent turns per run. Default 3.
    pub max_turns: u32,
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
}

/// Default for [`TriggerConfig::prompts`].
pub const DEFAULT_PROMPTS_TEMPLATE: &str = "tests/{skill}/triggers.yaml";

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            runs: 3,
            max_turns: 3,
            max_runs: 60,
            prompts: DEFAULT_PROMPTS_TEMPLATE.to_string(),
            confirm_runs: 2,
        }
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
budget: { always_loaded: 2000 }
prune: { runs: 5 }
rules:
  filler: { severity: info, phrases: ["best practices"] }
  emphasis: off
steering: { chars_per_token: 3.5 }
trigger: { max_runs: 10 }
hook: { note: "Check the rest of the file", note_always: true }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".aptitude.yaml");
        std::fs::write(&path, yaml).unwrap();

        let c = LintConfig::load(&path).unwrap();
        assert_eq!(c.extends, vec!["aptitude:facts", "./team-style.yaml"]);
        assert_eq!(c.budget.always_loaded, Some(2000));
        assert_eq!(c.budget.per_file, None);
        assert_eq!(c.prune.runs, 5);
        assert_eq!(c.prune.counts_as_change, vec!["assertions"]);
        assert_eq!(c.rules.len(), 2);
        assert_eq!(c.steering.chars_per_token, 3.5);
        assert_eq!(c.trigger, TriggerConfig { max_runs: 10, ..TriggerConfig::default() });
        assert_eq!(c.trigger.prompts, "tests/{skill}/triggers.yaml");
        assert_eq!(c.trigger.confirm_runs, 2);
        assert_eq!(c.hook.note.as_deref(), Some("Check the rest of the file"));
        assert!(c.hook.note_always);
        assert_eq!(LintConfig::default().hook, HookConfig::default());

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
