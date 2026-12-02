//! Lint configuration: the lint keys of `.aptitude.yaml` (`extends`, `rules`, `steering`),
//! taken from the one [`crate::config::Config`].

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::Config;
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
    /// Which files count as steering.
    pub steering: SteeringConfig,
}

impl Default for LintConfig {
    fn default() -> Self {
        LintConfig::from(&Config::default())
    }
}

impl From<&Config> for LintConfig {
    fn from(c: &Config) -> Self {
        Self { extends: c.extends.clone(), rules: c.rules.clone(), steering: c.steering.clone() }
    }
}

impl LintConfig {
    /// The lint keys of the config file at `path` (see [`Config::load`]).
    pub fn load(path: &Path) -> anyhow::Result<LintConfig> {
        Ok(LintConfig::from(&Config::load(path)?.0))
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
        assert_eq!(c.rules.len(), 2);
        assert_eq!(c.steering.chars_per_token, 3.5);

        // The run-side keys of the same file.
        let rc = Config::find(dir.path()).unwrap();
        assert_eq!(rc.defaults.model.as_deref(), Some("sonnet"));
        assert_eq!(rc.prune.runs, 5);
        assert_eq!(rc.trigger, crate::config::TriggerConfig { max_runs: 10, ..Default::default() });
        assert_eq!(rc.file(), Some(path.canonicalize().unwrap().as_path()));
        assert_eq!(LintConfig::from(&rc), c);
    }

    #[test]
    fn defaults() {
        let c = LintConfig::default();
        assert_eq!(c.extends, vec!["aptitude:facts"]);
        assert_eq!(c.steering.chars_per_token, 4.0);
        assert!(c.rules.is_empty());
        // A test's partial lint YAML takes the same defaults.
        let parsed: LintConfig = serde_yaml::from_str("rules: { emphasis: off }").unwrap();
        assert_eq!(parsed.extends, c.extends);
    }
}
