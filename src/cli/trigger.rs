//! `aptitude trigger`: measure how reliably a skill triggers on should / shouldn't prompts.

/// Arguments of `aptitude trigger`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct TriggerArgs {
    /// Skill name to test
    pub skill: Option<String>,

    /// Test every skill in the repo
    #[arg(long)]
    pub all: bool,

    /// Generate should / shouldn't-trigger prompts for the skill
    #[arg(long)]
    pub generate: bool,

    /// Runs per prompt (overrides `trigger.runs` in config)
    #[arg(long)]
    pub runs: Option<u32>,

    /// Keep sibling skills installed during runs (tests confusion between skills)
    #[arg(long)]
    pub with_siblings: bool,

    /// Spend cap: max total agent runs (overrides `trigger.max_runs` in config)
    #[arg(long)]
    pub max_runs: Option<u32>,

    /// Print results as JSON
    #[arg(long)]
    pub json: bool,

    /// Model for the agent runs
    #[arg(long)]
    pub model: Option<String>,
}

/// Run `aptitude trigger`; returns the exit code.
pub fn run(args: &TriggerArgs) -> anyhow::Result<i32> {
    let _ = args;
    super::not_implemented("trigger")
}
