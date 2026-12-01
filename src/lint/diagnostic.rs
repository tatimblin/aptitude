//! Diagnostics, typed fixes, and the [`Rule`] trait that every lint rule (built-in or not)
//! implements.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::steering::{Coverage, SteeringModel};

/// How serious a finding is. Ordered `Info < Warning < Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Informational; never fails a run.
    Info,
    /// Counts toward `--max-warnings`.
    Warning,
    /// Fails the run (non-zero exit).
    Error,
}

/// Which layer a rule belongs to (PRD section 6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    /// Checkable facts (stale refs, cost, coverage). On by default.
    Fact,
    /// Facts compared against user-set numbers (budgets). On with neutral defaults.
    Threshold,
    /// Style opinions. Off unless opted in via a preset or config.
    Opinion,
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Rule name, e.g. `stale-ref`.
    pub rule: String,
    /// Effective severity (after config).
    pub severity: Severity,
    /// The rule's layer.
    pub layer: Layer,
    /// Where the rule came from: a preset (`"aptitude:facts"`), a rule file
    /// (`"./team-style.yaml"`), or a script (`"script:./rules/x.sh"`).
    pub origin: String,
    /// Repo-relative path of the file the finding is in.
    pub path: PathBuf,
    /// 1-based line of the finding (0 = whole file).
    pub line: u32,
    /// ID of the item the finding is about, if any.
    pub item_id: Option<String>,
    /// One-line human message.
    pub message: String,
    /// Supporting detail lines (e.g. "same rule as CLAUDE.md:4", a `prune` command to run).
    pub evidence: Vec<String>,
    /// Typed fixes that would resolve the finding, best first.
    pub fixes: Vec<Edit>,
}

/// A typed edit on steering, addressed by item ID. Serialized with tag `"op"`, e.g.
/// `{"op": "move", "item": "...", "to": "db/CLAUDE.md"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Edit {
    /// Delete the item.
    Remove {
        /// Item ID.
        item: String,
    },
    /// Move the item to another (repo-relative) steering file.
    Move {
        /// Item ID.
        item: String,
        /// Destination file, repo-relative.
        to: PathBuf,
    },
    /// Replace the item's text.
    Replace {
        /// Item ID.
        item: String,
        /// New text for the whole item.
        text: String,
    },
    /// Remove the item and add a permission rule (e.g. a `deny` entry) instead.
    ToPermission {
        /// Item ID.
        item: String,
        /// Permission pattern, e.g. `Bash(npm *)`.
        pattern: String,
    },
}

/// The resolved configuration of one enabled rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleConfig {
    /// Effective severity.
    pub severity: Severity,
    /// Rule-specific parameters from config (everything except `severity`); `Null` if none.
    pub params: serde_yaml::Value,
    /// Where the rule was enabled from (see [`Diagnostic::origin`]).
    pub origin: String,
}

impl RuleConfig {
    /// Deserialize `params` into the rule's own parameter type; `Null` gives `T::default()`.
    pub fn params<T: DeserializeOwned + Default>(&self) -> anyhow::Result<T> {
        if self.params.is_null() {
            return Ok(T::default());
        }
        Ok(serde_yaml::from_value(self.params.clone())?)
    }
}

/// Everything a rule's [`Rule::check`] can see.
#[derive(Debug, Clone, Copy)]
pub struct Ctx<'a> {
    /// The steering model being linted.
    pub model: &'a SteeringModel,
    /// This rule's resolved config.
    pub rule: &'a RuleConfig,
    /// Absolute repo root (same as `model.root`, for resolving paths on disk).
    pub root: &'a Path,
    /// Test coverage of steering sources, when computed.
    pub coverage: Option<&'a Coverage>,
    /// The steering model at a base commit (`lint --base`, `check --changed`), for diff
    /// rules; its `root` is the extracted base tree. `None` = no base: diff rules report
    /// nothing.
    pub base: Option<&'a SteeringModel>,
}

impl Ctx<'_> {
    /// A diagnostic with `severity` and `origin` taken from the rule config, `layer` as
    /// given, and empty `item_id`, `evidence` and `fixes` for the caller to fill.
    pub fn diag(
        &self,
        rule: &str,
        layer: Layer,
        path: impl Into<PathBuf>,
        line: u32,
        message: impl Into<String>,
    ) -> Diagnostic {
        Diagnostic {
            rule: rule.to_string(),
            severity: self.rule.severity,
            layer,
            origin: self.rule.origin.clone(),
            path: path.into(),
            line,
            item_id: None,
            message: message.into(),
            evidence: Vec::new(),
            fixes: Vec::new(),
        }
    }
}

/// A lint rule. Built-in rules use this same trait.
pub trait Rule: Send + Sync {
    /// Rule name as used in config and output, e.g. `stale-ref`.
    fn name(&self) -> &'static str;
    /// The rule's layer.
    fn layer(&self) -> Layer;
    /// Severity when config does not set one.
    fn default_severity(&self) -> Severity;
    /// Presets that enable this rule, e.g. `["aptitude:facts"]`.
    fn presets(&self) -> &'static [&'static str];
    /// One-line description for help and SARIF.
    fn description(&self) -> &'static str;
    /// Run the rule over the model.
    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_order() {
        assert!(Severity::Info < Severity::Warning && Severity::Warning < Severity::Error);
    }

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(default)]
    struct P {
        limit: u32,
    }

    #[test]
    fn params_null_and_value() {
        let mut rc = RuleConfig {
            severity: Severity::Warning,
            params: serde_yaml::Value::Null,
            origin: "aptitude:facts".into(),
        };
        assert_eq!(rc.params::<P>().unwrap(), P::default());
        rc.params = serde_yaml::from_str("limit: 7").unwrap();
        assert_eq!(rc.params::<P>().unwrap(), P { limit: 7 });
    }

    #[test]
    fn edit_serializes_with_op_tag() {
        let v = serde_json::to_value(Edit::ToPermission { item: "x".into(), pattern: "p".into() })
            .unwrap();
        assert_eq!(v, serde_json::json!({"op": "to_permission", "item": "x", "pattern": "p"}));
    }
}
