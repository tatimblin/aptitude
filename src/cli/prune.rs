//! `aptitude prune`: check whether removing a steering item changes agent behavior.

/// Arguments of `aptitude prune`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct PruneArgs {
    /// Item to test: `path:line` (e.g. CLAUDE.md:12) or an item ID
    pub target: String,

    /// Runs per variant (overrides `prune.runs` in config)
    #[arg(long)]
    pub runs: Option<u32>,

    /// Model for the agent runs
    #[arg(long)]
    pub model: Option<String>,

    /// Apply the removal when no behavior change is detected (after confirmation)
    #[arg(long)]
    pub apply: bool,

    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

/// Run `aptitude prune`; returns the exit code.
pub fn run(args: &PruneArgs) -> anyhow::Result<i32> {
    let _ = args;
    super::not_implemented("prune")
}
