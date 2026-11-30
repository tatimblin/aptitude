//! `aptitude lint`: static and cost rules over the steering model.

use std::path::PathBuf;

/// Output format of `aptitude lint`.
#[derive(clap::ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Format {
    /// Human-readable, grouped by file
    #[default]
    Text,
    /// JSON array of diagnostics
    Json,
    /// SARIF 2.1.0
    Sarif,
}

/// Arguments of `aptitude lint`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct LintArgs {
    /// Steering files or directories to lint (default: the whole repo)
    pub paths: Vec<PathBuf>,

    /// Shorthand for `--format json`
    #[arg(long)]
    pub json: bool,

    /// Output format
    #[arg(long, value_enum, default_value = "text")]
    pub format: Format,

    /// Exit non-zero when there are more than this many warnings
    #[arg(long)]
    pub max_warnings: Option<usize>,

    /// Only run these rules (repeatable)
    #[arg(long)]
    pub rule: Vec<String>,

    /// Hook mode: read a PostToolUse hook JSON payload on stdin and lint the written file
    #[arg(long)]
    pub hook: bool,
}

/// Run `aptitude lint`; returns the exit code.
pub fn run(args: &LintArgs) -> anyhow::Result<i32> {
    let _ = args;
    super::not_implemented("lint")
}
