//! Configuration file support for aptitude.
//!
//! This module handles loading and discovering `.aptitude.yaml` configuration files.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::agents::AgentOptions;

/// Default configuration embedded at compile time.
const DEFAULT_CONFIG_STR: &str = include_str!("../default.aptitude.yaml");

/// Parsed default config, initialized once on first access.
#[cfg(feature = "yaml")]
fn default_config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        serde_yaml::from_str(DEFAULT_CONFIG_STR)
            .expect("embedded default.aptitude.yaml should be valid YAML")
    })
}

/// The default config without the `yaml` feature: the values of `default.aptitude.yaml`.
#[cfg(not(feature = "yaml"))]
fn default_config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    let _ = DEFAULT_CONFIG_STR;
    CONFIG.get_or_init(|| Config {
        test_pattern: "*.aptitude.{yaml,yml}".into(),
        root: None,
        recursive: true,
        exclude: vec!["target".into(), "node_modules".into(), ".git".into()],
        defaults: RunDefaults::default(),
        ledger: true,
        run: RunConfig::default(),
        trigger_alias: TriggerAlias::default(),
    })
}

/// Configuration for test discovery and run defaults.
///
/// Every field is optional in `.aptitude.yaml`; missing fields take the
/// value from the embedded `default.aptitude.yaml`.
#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    /// Glob pattern for matching test files.
    #[serde(default = "default_test_pattern")]
    pub test_pattern: String,

    /// Root directory to start search.
    #[serde(default)]
    pub root: Option<PathBuf>,

    /// Whether to scan directories recursively.
    #[serde(default = "default_recursive")]
    pub recursive: bool,

    /// Directories to exclude from scanning (and from workspace snapshots).
    #[serde(default = "default_exclude")]
    pub exclude: Vec<String>,

    /// Default run options, overridden by the test file and then the CLI.
    #[serde(default)]
    pub defaults: RunDefaults,

    /// Record every agent run in the run ledger (`.aptitude/runs.jsonl`) and reuse earlier
    /// runs from it. `ledger: false` turns both off. Default true.
    #[serde(default = "default_ledger")]
    pub ledger: bool,

    /// `run:` spend limits and token estimates for `aptitude run`.
    #[serde(default)]
    pub run: RunConfig,

    /// The `trigger:` keys this config reads: only `max_runs`, the old name of
    /// `run.max_runs` (the rest of `trigger:` is read by the lint config).
    #[serde(default, rename = "trigger")]
    pub trigger_alias: TriggerAlias,
}

/// Default for [`RunConfig::max_runs`].
pub const DEFAULT_MAX_RUNS: u32 = 60;

/// The `run:` block of `.aptitude.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RunConfig {
    /// Most new agent runs one `aptitude run` may start, over the whole plan (tests, trigger
    /// prompts, `--without` arms). Over it, `run` prints the plan, runs nothing and exits 2.
    /// `--max-runs` overrides. Default 60 (`trigger.max_runs` is read as an alias).
    pub max_runs: Option<u32>,
    /// Optional cap on the plan's estimated tokens, the same way. Off by default.
    pub max_tokens: Option<u64>,
    /// Tokens per run assumed for a test or trigger prompt with no ledger history.
    pub default_tokens_per_run: DefaultTokens,
    /// Prompt cache TTL for agent runs: `5m`, `1h` or `default` (see the agent adapter).
    pub cache_ttl: Option<String>,
}

/// `run.default_tokens_per_run`: the estimate used when the ledger has no runs to go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct DefaultTokens {
    /// One YAML test run. Default 50,000.
    pub test: u64,
    /// One trigger prompt run. Default 35,000.
    pub trigger: u64,
}

impl Default for DefaultTokens {
    fn default() -> Self {
        Self { test: 50_000, trigger: 35_000 }
    }
}

/// `trigger.max_runs`, read as an alias of `run.max_runs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TriggerAlias {
    pub max_runs: Option<u32>,
}

fn default_ledger() -> bool {
    true
}

// These field defaults read the embedded config, so the embedded file must set
// `test_pattern`, `recursive` and `exclude` explicitly (checked by a test);
// otherwise parsing it would re-enter `default_config()`.
fn default_test_pattern() -> String {
    default_config().test_pattern.clone()
}

fn default_recursive() -> bool {
    default_config().recursive
}

fn default_exclude() -> Vec<String> {
    default_config().exclude.clone()
}

/// Agent run options that can be layered: config defaults < test file < CLI.
///
/// `None` (or an absent list) means "not set at this layer". When merging,
/// scalars and lists from a higher layer replace the lower layer's value;
/// `agent_args` are appended instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RunSettings {
    pub permission_mode: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub model: Option<String>,
    pub agent_args: Vec<String>,
    /// MCP servers: `isolated` (default) or `allow`. See [`McpMode`].
    pub mcp: Option<McpMode>,
}

/// Which MCP servers a run may load.
///
/// `isolated` (the default) keeps the user's own servers out of test runs: the claude.ai
/// connectors of the logged-in account (Gmail, Calendar, Drive, ...) and user-scope servers
/// load even under `--setting-sources project`. Isolation passes `--strict-mcp-config`, plus
/// `--mcp-config <workdir>/.mcp.json` when the workspace has one, so the project's own servers
/// still load. `allow` passes neither flag. Claude only; other agents ignore it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpMode {
    #[default]
    Isolated,
    Allow,
}

/// The `defaults:` block of `.aptitude.yaml`.
pub type RunDefaults = RunSettings;

impl RunSettings {
    /// Layer `higher` on top of `self`.
    pub fn merged_with(mut self, higher: &RunSettings) -> RunSettings {
        if higher.permission_mode.is_some() {
            self.permission_mode = higher.permission_mode.clone();
        }
        if higher.allowed_tools.is_some() {
            self.allowed_tools = higher.allowed_tools.clone();
        }
        if higher.disallowed_tools.is_some() {
            self.disallowed_tools = higher.disallowed_tools.clone();
        }
        if higher.model.is_some() {
            self.model = higher.model.clone();
        }
        if higher.mcp.is_some() {
            self.mcp = higher.mcp;
        }
        self.agent_args.extend(higher.agent_args.iter().cloned());
        self
    }

    /// Resolve config defaults < test < CLI into agent options.
    pub fn resolve(config: &RunSettings, test: &RunSettings, cli: &RunSettings) -> AgentOptions {
        config
            .clone()
            .merged_with(test)
            .merged_with(cli)
            .into_options()
    }

    /// Convert into the options passed to an agent adapter.
    pub fn into_options(self) -> AgentOptions {
        AgentOptions {
            permission_mode: self.permission_mode,
            allowed_tools: self.allowed_tools.unwrap_or_default(),
            disallowed_tools: self.disallowed_tools.unwrap_or_default(),
            model: self.model,
            extra_args: self.agent_args,
            isolate_mcp: self.mcp.unwrap_or_default() == McpMode::Isolated,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        default_config().clone()
    }
}

impl Config {
    /// Discover config by searching from start_dir upward.
    /// Returns (config, config_dir) for root path resolution.
    ///
    /// A config file that exists but fails to parse is ignored; use
    /// [`Config::try_discover`] to surface that error.
    pub fn discover(start_dir: &Path) -> Option<(Self, PathBuf)> {
        Self::try_discover(start_dir).ok().flatten()
    }

    /// Like [`Config::discover`], but returns an error when a config file is
    /// found and cannot be read or parsed.
    pub fn try_discover(start_dir: &Path) -> Result<Option<(Self, PathBuf)>> {
        let Some(config_path) = find_config_file(start_dir) else {
            return Ok(None);
        };
        Self::load(&config_path).map(Some)
    }

    /// Load config from explicit path.
    pub fn load(path: &Path) -> Result<(Self, PathBuf)> {
        let config_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let config = load_config(path)?;
        Ok((config, config_dir))
    }

    /// The run cap: `run.max_runs`, else the old `trigger.max_runs`, else
    /// [`DEFAULT_MAX_RUNS`].
    pub fn max_runs(&self) -> u32 {
        self.run.max_runs.or(self.trigger_alias.max_runs).unwrap_or(DEFAULT_MAX_RUNS)
    }

    /// Merge CLI overrides into this config.
    pub fn with_overrides(mut self, pattern: Option<String>, root: Option<PathBuf>, no_recursive: bool) -> Self {
        if let Some(p) = pattern {
            self.test_pattern = p;
        }
        if let Some(r) = root {
            self.root = Some(r);
        }
        if no_recursive {
            self.recursive = false;
        }
        self
    }

    /// Get the search directory, resolving root relative to config_dir if needed.
    pub fn search_dir(&self, base_dir: &Path, config_dir: Option<&Path>) -> PathBuf {
        match (&self.root, config_dir) {
            (Some(root), Some(dir)) => dir.join(root),
            (Some(root), None) => base_dir.join(root),
            (None, _) => base_dir.to_path_buf(),
        }
    }
}

/// Search for a config file starting from start_dir and walking up to root.
pub fn find_config_file(start: &Path) -> Option<PathBuf> {
    let mut current = start.canonicalize().ok()?;

    loop {
        let candidate = current.join(".aptitude.yaml");
        if candidate.exists() {
            return Some(candidate);
        }

        if !current.pop() {
            return None;
        }
    }
}

/// Load and parse a config file.
fn load_config(path: &Path) -> Result<Config> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {:?}", path))?;
    #[cfg(feature = "yaml")]
    {
        let config: Config = serde_yaml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {:?}", path))?;
        Ok(config)
    }
    #[cfg(not(feature = "yaml"))]
    {
        let _ = content;
        anyhow::bail!("reading {:?} needs the `yaml` feature", path)
    }
}

#[cfg(all(test, feature = "yaml"))]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.test_pattern, "*.aptitude.{yaml,yml}");
        assert!(config.recursive);
        assert!(config.exclude.contains(&"target".to_string()));
    }

    #[test]
    fn test_embedded_default_sets_every_defaulted_field() {
        let raw: serde_yaml::Value = serde_yaml::from_str(DEFAULT_CONFIG_STR).unwrap();
        for key in ["test_pattern", "recursive", "exclude"] {
            assert!(raw.get(key).is_some(), "default.aptitude.yaml must set `{key}`");
        }
    }

    #[test]
    fn test_partial_config_uses_defaults() {
        let config: Config = serde_yaml::from_str("recursive: false\n").unwrap();
        assert!(!config.recursive);
        assert_eq!(config.test_pattern, "*.aptitude.{yaml,yml}");
        assert!(config.exclude.contains(&".git".to_string()));
        assert_eq!(config.defaults, RunSettings::default());

        let empty: Config = serde_yaml::from_str("{}").unwrap();
        assert!(empty.recursive);
        assert!(empty.ledger, "the ledger is on by default");
        let off: Config = serde_yaml::from_str("ledger: false\n").unwrap();
        assert!(!off.ledger);
    }

    #[test]
    fn test_config_defaults_block() {
        let yaml = "defaults:\n  permission_mode: acceptEdits\n  allowed_tools: [\"Bash(make *)\"]\n  agent_args: [--setting-sources, project]\n";
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.defaults.permission_mode.as_deref(), Some("acceptEdits"));
        assert_eq!(config.defaults.allowed_tools, Some(vec!["Bash(make *)".to_string()]));
        assert_eq!(config.defaults.agent_args, vec!["--setting-sources", "project"]);
        assert_eq!(config.test_pattern, "*.aptitude.{yaml,yml}");
    }

    #[test]
    fn test_try_discover_reports_parse_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".aptitude.yaml"), "recursive: [not a bool\n").unwrap();
        assert!(Config::try_discover(dir.path()).is_err());
        assert!(Config::discover(dir.path()).is_none());
    }

    #[test]
    fn test_precedence_cli_over_test_over_config() {
        let config = RunSettings {
            permission_mode: Some("default".into()),
            allowed_tools: Some(vec!["Read".into()]),
            disallowed_tools: Some(vec!["WebFetch".into()]),
            model: Some("haiku".into()),
            agent_args: vec!["--a".into()],
            mcp: None,
        };
        let test = RunSettings {
            permission_mode: Some("acceptEdits".into()),
            allowed_tools: Some(vec!["Bash(make *)".into(), "Edit".into()]),
            agent_args: vec!["--b".into()],
            ..Default::default()
        };
        let cli = RunSettings {
            model: Some("opus".into()),
            allowed_tools: Some(vec!["Write".into()]),
            agent_args: vec!["--c".into()],
            ..Default::default()
        };

        let opts = RunSettings::resolve(&config, &test, &cli);
        assert_eq!(opts.permission_mode.as_deref(), Some("acceptEdits")); // test over config
        assert_eq!(opts.allowed_tools, vec!["Write"]); // CLI replaces the whole list
        assert_eq!(opts.disallowed_tools, vec!["WebFetch"]); // config only
        assert_eq!(opts.model.as_deref(), Some("opus")); // CLI over config
        assert_eq!(opts.extra_args, vec!["--a", "--b", "--c"]); // appended in order

        let none = RunSettings::default();
        let only_config = RunSettings::resolve(&config, &none, &none);
        assert_eq!(only_config.model.as_deref(), Some("haiku"));
        assert_eq!(only_config.allowed_tools, vec!["Read"]);

        // An explicitly empty list at a higher layer still replaces.
        let clear = RunSettings { allowed_tools: Some(vec![]), ..Default::default() };
        assert!(RunSettings::resolve(&config, &clear, &none).allowed_tools.is_empty());
    }

    #[test]
    fn mcp_isolated_by_default_and_allow_opts_out() {
        let none = RunSettings::default();
        assert!(RunSettings::resolve(&none, &none, &none).isolate_mcp);
        let allow = RunSettings { mcp: Some(McpMode::Allow), ..Default::default() };
        assert!(!RunSettings::resolve(&allow, &none, &none).isolate_mcp);
        // A test's `mcp: isolated` overrides a config `allow`.
        let iso = RunSettings { mcp: Some(McpMode::Isolated), ..Default::default() };
        assert!(RunSettings::resolve(&allow, &iso, &none).isolate_mcp);

        let config: Config = serde_yaml::from_str("defaults:\n  mcp: allow\n").unwrap();
        assert_eq!(config.defaults.mcp, Some(McpMode::Allow));
        assert!(serde_yaml::from_str::<Config>("defaults:\n  mcp: yes-please\n").is_err());
    }

    #[test]
    fn run_block_and_max_runs_alias() {
        let c = Config::default();
        assert_eq!(c.max_runs(), 60);
        assert_eq!(c.run.max_tokens, None);
        assert_eq!(c.run.default_tokens_per_run, DefaultTokens { test: 50_000, trigger: 35_000 });
        let c: Config = serde_yaml::from_str("trigger: { max_runs: 9, runs: 2 }\n").unwrap();
        assert_eq!(c.max_runs(), 9, "trigger.max_runs is an alias");
        let c: Config = serde_yaml::from_str(
            "run: { max_runs: 100, max_tokens: 2000000, default_tokens_per_run: { trigger: 1000 } }\ntrigger: { max_runs: 9 }\n",
        )
        .unwrap();
        assert_eq!(c.max_runs(), 100, "run.max_runs wins over the alias");
        assert_eq!(c.run.max_tokens, Some(2_000_000));
        assert_eq!(c.run.default_tokens_per_run, DefaultTokens { test: 50_000, trigger: 1000 });
    }

    #[test]
    fn test_with_overrides() {
        let config = Config::default()
            .with_overrides(Some("*.test.yaml".to_string()), None, true);
        assert_eq!(config.test_pattern, "*.test.yaml");
        assert!(!config.recursive);
    }

    #[test]
    fn test_search_dir_with_root() {
        let config = Config {
            root: Some(PathBuf::from("tests")),
            ..Config::default()
        };

        let base = Path::new("/project");
        let config_dir = Path::new("/project/subdir");

        assert_eq!(config.search_dir(base, Some(config_dir)), PathBuf::from("/project/subdir/tests"));
    }

    #[test]
    fn test_search_dir_without_root() {
        let config = Config::default();
        let base = Path::new("/project/tests");

        assert_eq!(config.search_dir(base, None), PathBuf::from("/project/tests"));
    }
}
