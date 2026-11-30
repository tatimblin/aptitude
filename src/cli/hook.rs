//! `aptitude hook`: install a Claude Code PostToolUse hook that lints steering on write.

/// Arguments of `aptitude hook`.
#[derive(clap::Args, Debug, Clone)]
pub struct HookArgs {
    /// Hook action
    #[command(subcommand)]
    pub cmd: HookCmd,
}

/// `aptitude hook` subcommands.
#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum HookCmd {
    /// Add a PostToolUse hook that runs `aptitude lint --hook` on steering writes
    Install {
        /// Install into the user settings (~/.claude/settings.json) instead of the project's
        #[arg(long)]
        user: bool,
    },
    /// Remove the hook added by `install`
    Uninstall,
}

/// Run `aptitude hook`; returns the exit code.
pub fn run(args: &HookArgs) -> anyhow::Result<i32> {
    let _ = args;
    super::not_implemented("hook")
}
