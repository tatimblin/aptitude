//! `aptitude model`: folded into `aptitude profile`. A thin shim until the subcommand is
//! removed from the CLI.

use std::path::PathBuf;

/// Arguments of `aptitude model`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct ModelArgs {
    /// Repo root (default: the enclosing git repo, else the current directory)
    pub path: Option<PathBuf>,

    /// Print the profile summary as JSON
    #[arg(long)]
    pub json: bool,

    /// List every steering file
    #[arg(long)]
    pub files: bool,
}

/// Run `aptitude model` as `aptitude profile`; returns the exit code.
pub fn run(args: &ModelArgs) -> anyhow::Result<i32> {
    super::profile::run(&super::profile::ProfileArgs {
        path: args.path.clone(),
        json: args.json,
        files: args.files,
        ..Default::default()
    })
}
