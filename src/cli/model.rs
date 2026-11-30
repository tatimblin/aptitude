//! `aptitude model`: print the steering model.

use std::path::PathBuf;

/// Arguments of `aptitude model`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ModelArgs {
    /// Repo root to build the model for (default: current directory)
    pub path: Option<PathBuf>,

    /// Print the model as JSON (the versioned format in docs/design/steering-lint.md)
    #[arg(long)]
    pub json: bool,
}

/// Run `aptitude model`; returns the exit code.
pub fn run(args: &ModelArgs) -> anyhow::Result<i32> {
    let _ = args;
    super::not_implemented("model")
}
