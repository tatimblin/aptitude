//! `.aptitude.yaml`: the one reader of the config file.
//!
//! [`Config`] holds every key. Test discovery (`test_pattern`, `root`, `recursive`,
//! `exclude`), the run side (`defaults`, `ledger`, `run`, `prune`, `trigger`) and, with the
//! `yaml` feature, the lint side (`extends`, `rules`, `steering`; see
//! [`crate::lint::LintConfig`]). Load it once with [`Config::find`] (or [`Config::load`] for
//! an explicit path) and pass it down.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::agents::{AgentOptions, CacheTtl};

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
        prune: PruneConfig::default(),
        trigger: TriggerConfig::default(),
        file: None,
    })
}

/// Everything `.aptitude.yaml` sets.
///
/// Every field is optional in `.aptitude.yaml`; missing fields take the
/// value from the embedded `default.aptitude.yaml`. Unknown keys are ignored.
#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    // --- Test discovery ---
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

    // --- Run side ---
    /// Default run options, overridden by the test file and then the CLI.
    #[serde(default)]
    pub defaults: RunDefaults,

    /// Record every agent run in the run ledger (`.aptitude/runs.jsonl`) and reuse earlier
    /// runs from it. `ledger: false` turns both off. Default true.
    #[serde(default = "default_ledger")]
    pub ledger: bool,

    /// `run:` spend limits, token estimates and the prompt-cache TTL for `aptitude run`.
    #[serde(default)]
    pub run: RunConfig,

    /// `prune:` settings for `aptitude run --without`.
    #[serde(default)]
    pub prune: PruneConfig,

    /// `trigger:` settings for trigger files in `aptitude run`. Its `max_runs` is also read
    /// as the old name of `run.max_runs`.
    #[serde(default)]
    pub trigger: TriggerConfig,

    /// `stats:` thresholds of the stats vocabulary (`run --stats`, `run --without`). Read
    /// with [`Config::stats`], which checks them.
    #[cfg(feature = "yaml")]
    #[serde(default)]
    pub stats: crate::stats::StatsConfig,

    // --- Lint side (see `crate::lint::LintConfig`) ---
    /// Presets and rule files to enable, in order: `aptitude:facts` or a path (relative to
    /// the config file). Default `["aptitude:facts"]`.
    #[cfg(feature = "yaml")]
    #[serde(default = "default_extends")]
    pub extends: Vec<String>,

    /// Per-rule overrides: rule name → `off`, a severity string (`error`/`warning`/`info`),
    /// or a map with optional `severity` plus rule-specific params.
    #[cfg(feature = "yaml")]
    #[serde(default)]
    pub rules: std::collections::BTreeMap<String, serde_yaml::Value>,

    /// Which files count as steering.
    #[cfg(feature = "yaml")]
    #[serde(default)]
    pub steering: crate::steering::SteeringConfig,

    // --- Not keys ---
    /// The file this config was read from; `None` for the embedded default.
    #[serde(skip)]
    pub file: Option<PathBuf>,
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
    /// Prompt cache TTL for agent runs: `5m`, `1h` or `default`. Read with
    /// [`Config::cache_ttl`].
    pub cache_ttl: Option<String>,
}

/// `run.default_tokens_per_run`: the estimate used when the ledger has no runs to go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct DefaultTokens {
    /// One YAML test run. Default 50,000.
    pub test: u64,
    /// One trigger prompt run. Default 8,000.
    pub trigger: u64,
}

impl Default for DefaultTokens {
    fn default() -> Self {
        Self { test: 50_000, trigger: 8_000 }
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
    /// Spend cap: max total agent runs per invocation. Default 60. Also the old name of
    /// `run.max_runs`.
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
            max_runs: DEFAULT_MAX_RUNS,
            prompts: DEFAULT_PROMPTS_TEMPLATE.to_string(),
            confirm_runs: 2,
            min_should: 0.8,
            max_should_not: 0.2,
            siblings: true,
        }
    }
}

#[cfg(feature = "yaml")]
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

fn default_ledger() -> bool {
    true
}

#[cfg(feature = "yaml")]
fn default_extends() -> Vec<String> {
    vec!["aptitude:facts".to_string()]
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
    /// The config found from `start` upward, or the default without a file. A file that
    /// cannot be read or parsed is an error. [`Config::file`] says which file was read.
    pub fn find(start: &Path) -> Result<Self> {
        Ok(Self::try_discover(start)?.map(|(c, _)| c).unwrap_or_default())
    }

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

    /// The file this config was read from; `None` for the default config.
    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// The run cap: `run.max_runs`, else the old `trigger.max_runs`, else
    /// [`DEFAULT_MAX_RUNS`] (the default of `trigger.max_runs`).
    pub fn max_runs(&self) -> u32 {
        self.run.max_runs.unwrap_or(self.trigger.max_runs)
    }

    /// `run.cache_ttl`: the default when unset; a bad value is an error.
    pub fn cache_ttl(&self) -> Result<CacheTtl> {
        let Some(name) = self.run.cache_ttl.as_deref() else {
            return Ok(CacheTtl::default());
        };
        if let Some(ttl) = CacheTtl::from_name(name) {
            return Ok(ttl);
        }
        #[cfg(feature = "yaml")]
        if let Some(e) = self.file.as_deref().and_then(cache_ttl_error) {
            anyhow::bail!("{e}");
        }
        anyhow::bail!("run.cache_ttl must be 5m, 1h or default (got {name})")
    }

    /// `stats:`, checked: `min_gap` and `max_p` must be between 0 and 1.
    #[cfg(feature = "yaml")]
    pub fn stats(&self) -> Result<crate::stats::StatsConfig> {
        let s = self.stats;
        let file = self.file.as_deref().unwrap_or(Path::new(".aptitude.yaml")).display();
        if !(0.0..=1.0).contains(&s.min_gap) {
            anyhow::bail!("{file}: stats.min_gap must be between 0 and 1");
        }
        if !(0.0..=1.0).contains(&s.max_p) {
            anyhow::bail!("{file}: stats.max_p must be between 0 and 1");
        }
        Ok(s)
    }

    /// The steering config for the project at `root`: `steering:`, with the fixture
    /// directories of the project's tests excluded (fixtures are sample projects for tests,
    /// not the project's steering).
    #[cfg(feature = "yaml")]
    pub fn steering_config(&self, root: &Path) -> crate::steering::SteeringConfig {
        let mut out = self.steering.clone();
        out.exclude.extend(crate::experiment::coverage::fixture_excludes(root, self));
        out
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

/// Load and parse a config file. An empty file is the default config.
fn load_config(path: &Path) -> Result<Config> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {:?}", path))?;
    #[cfg(feature = "yaml")]
    {
        let mut config: Config = if content.trim().is_empty() {
            Config::default()
        } else {
            serde_yaml::from_str(&content).with_context(|| format!("Failed to parse config file: {:?}", path))?
        };
        config.file = Some(path.to_path_buf());
        Ok(config)
    }
    #[cfg(not(feature = "yaml"))]
    {
        let _ = content;
        anyhow::bail!("reading {:?} needs the `yaml` feature", path)
    }
}

/// The error for a bad `run.cache_ttl` in the file at `path`, worded with the YAML parser's
/// location of the value.
#[cfg(feature = "yaml")]
fn cache_ttl_error(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct File {
        #[serde(default)]
        run: Option<Run>,
    }
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Run {
        #[serde(default)]
        cache_ttl: Option<CacheTtl>,
    }
    let e = serde_yaml::from_str::<File>(&content).err()?;
    Some(format!("{}: run.cache_ttl must be 5m, 1h or default: {e}", path.display()))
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
        assert_eq!(c.run.default_tokens_per_run, DefaultTokens { test: 50_000, trigger: 8_000 });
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

    /// A config file in a fresh directory; returns the directory and the file's path.
    fn file_with(yaml: &str) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap().join(".aptitude.yaml");
        std::fs::write(&p, yaml).unwrap();
        (d, p)
    }

    #[test]
    fn every_key() {
        let yaml = r#"
test_pattern: "*.aptitude.yaml"
root: t
recursive: false
exclude: [target, .git]
ledger: false
defaults:
  permission_mode: acceptEdits
  allowed_tools: ["Bash(make *)"]
  disallowed_tools: [WebFetch]
  model: sonnet
  agent_args: ["--setting-sources", "project"]
  mcp: allow
run:
  max_runs: 10
  max_tokens: 100000
  default_tokens_per_run: { test: 1000, trigger: 100 }
  cache_ttl: 1h
extends: [aptitude:facts, ./team.yaml]
rules: { emphasis: off, filler: { severity: info } }
steering: { include: [docs/**], exclude: [old/**], chars_per_token: 3.5 }
prune: { runs: 2 }
trigger:
  runs: 2
  max_turns: 4
  reuse: false
  max_runs: 9
  prompts: "t/{skill}.yaml"
  confirm_runs: 1
  min_should: 0.7
  max_should_not: 0.3
  siblings: false
stats: { min_gap: 0.4 }
"#;
        let (d, p) = file_with(yaml);
        let c = Config::find(d.path()).unwrap();
        assert_eq!(c.file(), Some(p.as_path()));
        assert_eq!(c.test_pattern, "*.aptitude.yaml");
        assert_eq!(c.root, Some(PathBuf::from("t")));
        assert!(!c.recursive);
        assert_eq!(c.exclude, vec!["target", ".git"]);
        assert!(!c.ledger);
        assert_eq!(
            c.defaults,
            RunSettings {
                permission_mode: Some("acceptEdits".into()),
                allowed_tools: Some(vec!["Bash(make *)".into()]),
                disallowed_tools: Some(vec!["WebFetch".into()]),
                model: Some("sonnet".into()),
                agent_args: vec!["--setting-sources".into(), "project".into()],
                mcp: Some(McpMode::Allow),
            }
        );
        assert_eq!(
            c.run,
            RunConfig {
                max_runs: Some(10),
                max_tokens: Some(100_000),
                default_tokens_per_run: DefaultTokens { test: 1000, trigger: 100 },
                cache_ttl: Some("1h".into()),
            }
        );
        assert_eq!(c.max_runs(), 10);
        assert_eq!(c.cache_ttl().unwrap(), CacheTtl::OneHour);
        assert_eq!(c.extends, vec!["aptitude:facts", "./team.yaml"]);
        assert_eq!(c.rules.len(), 2);
        assert_eq!(
            c.steering,
            crate::steering::SteeringConfig {
                include: vec!["docs/**".into()],
                exclude: vec!["old/**".into()],
                chars_per_token: 3.5
            }
        );
        assert_eq!(c.prune, PruneConfig { runs: 2 });
        assert_eq!(
            c.trigger,
            TriggerConfig {
                runs: 2,
                max_turns: 4,
                reuse: false,
                max_runs: 9,
                prompts: "t/{skill}.yaml".into(),
                confirm_runs: 1,
                min_should: 0.7,
                max_should_not: 0.3,
                siblings: false,
            }
        );
        let t = c.trigger.thresholds().unwrap();
        assert_eq!((t.min_should, t.max_should_not), (0.7, 0.3));
        assert_eq!(c.stats().unwrap(), crate::stats::StatsConfig { min_gap: 0.4, ..Default::default() });
    }

    #[test]
    fn no_file_empty_file_and_comment_only_are_the_default() {
        let d = tempfile::tempdir().unwrap();
        let none = Config::find(d.path()).unwrap();
        assert_eq!(none.file(), None);
        for text in ["", "  \n", "# only a comment\n"] {
            let (d, p) = file_with(text);
            let c = Config::find(d.path()).unwrap();
            assert_eq!(c.file(), Some(p.as_path()));
            assert_eq!((c.test_pattern.as_str(), c.recursive, &c.exclude), ("*.aptitude.{yaml,yml}", true, &none.exclude));
            assert_eq!(c.extends, none.extends);
            assert_eq!((&c.prune, &c.trigger), (&PruneConfig::default(), &TriggerConfig::default()));
            assert_eq!(c.max_runs(), DEFAULT_MAX_RUNS);
            assert_eq!(c.cache_ttl().unwrap(), CacheTtl::FiveMinutes);
        }
    }

    #[test]
    fn parse_errors_name_the_file_and_the_key() {
        for (yaml, cause) in [
            ("recursive: maybe\n", "recursive: invalid type: string \"maybe\", expected a boolean at line 1 column 12"),
            ("prune: { runs: x }\n", "prune.runs: invalid type: string \"x\", expected u32 at line 1 column 16"),
            ("rules: 5\n", "rules: invalid type: integer `5`, expected a map at line 1 column 8"),
            (
                "steering: { chars_per_token: x }\n",
                "steering.chars_per_token: invalid type: string \"x\", expected f64 at line 1 column 30",
            ),
            (
                "defaults: { mcp: nope }\n",
                "defaults.mcp: unknown variant `nope`, expected `isolated` or `allow` at line 1 column 18",
            ),
        ] {
            let (d, p) = file_with(yaml);
            let e = Config::find(d.path()).unwrap_err();
            assert_eq!(e.to_string(), format!("Failed to parse config file: {p:?}"), "{yaml}");
            assert_eq!(e.root_cause().to_string(), cause, "{yaml}");
            assert_eq!(Config::load(&p).unwrap_err().to_string(), e.to_string());
            assert!(Config::discover(d.path()).is_none(), "discover ignores a broken file");
        }
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("nope.yaml");
        assert_eq!(Config::load(&missing).unwrap_err().to_string(), format!("Failed to read config file: {missing:?}"));
    }

    #[test]
    fn cache_ttl_values_and_error() {
        for (yaml, want) in [
            ("ledger: true\n", CacheTtl::FiveMinutes),
            ("run: { cache_ttl: 1h, max_runs: 5 }\n", CacheTtl::OneHour),
            ("run: { cache_ttl: default }\n", CacheTtl::AgentDefault),
            ("run: { cache_ttl: 5m }\n", CacheTtl::FiveMinutes),
        ] {
            let (d, _) = file_with(yaml);
            assert_eq!(Config::find(d.path()).unwrap().cache_ttl().unwrap(), want, "{yaml}");
        }
        // A bad value loads (only runs read it) and errors when read, naming the file and the
        // parser's location of the value.
        let (d, p) = file_with("run: { cache_ttl: 10m }\n");
        let c = Config::find(d.path()).unwrap();
        assert_eq!(
            c.cache_ttl().unwrap_err().to_string(),
            format!(
                "{}: run.cache_ttl must be 5m, 1h or default: run.cache_ttl: unknown variant `10m`, expected one of `5m`, `1h`, `default` at line 1 column 19",
                p.display()
            )
        );
        let (d, _) = file_with("run: { cache_ttl: 5 }\n");
        assert!(Config::find(d.path()).unwrap().cache_ttl().unwrap_err().to_string().contains("5m, 1h or default"));
        // A config built in code has no file to point at.
        let c = Config { run: RunConfig { cache_ttl: Some("2h".into()), ..Default::default() }, ..Config::default() };
        assert_eq!(c.cache_ttl().unwrap_err().to_string(), "run.cache_ttl must be 5m, 1h or default (got 2h)");
    }

    #[test]
    fn trigger_rates_must_be_rates() {
        let c: Config = serde_yaml::from_str("trigger: { min_should: 2 }\n").unwrap();
        assert_eq!(
            c.trigger.thresholds().unwrap_err().to_string(),
            "trigger.min_should must be a rate between 0 and 1 (got 2)"
        );
        let c: Config = serde_yaml::from_str("trigger: { max_should_not: -0.5 }\n").unwrap();
        assert_eq!(
            c.trigger.thresholds().unwrap_err().to_string(),
            "trigger.max_should_not must be a rate between 0 and 1 (got -0.5)"
        );
    }

    #[test]
    fn steering_config_excludes_test_fixtures() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("tests/a/fixture")).unwrap();
        std::fs::write(
            root.join("tests/a/t.aptitude.yaml"),
            "name: a\nprompt: p\nfixture: ./fixture\nassertions:\n  - tool: Read\n",
        )
        .unwrap();
        std::fs::write(root.join(".aptitude.yaml"), "steering: { exclude: [old/**] }\n").unwrap();
        let s = Config::find(&root).unwrap().steering_config(&root);
        assert_eq!(s.exclude, vec!["old/**", "tests/a/fixture/**"]);
    }
}
