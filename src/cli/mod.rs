//! Implementations of the steering subcommands (`model`, `lint`, `prune`, `trigger`, `hook`).
//!
//! Each submodule defines its clap `Args` struct and `run(&Args) -> anyhow::Result<i32>`,
//! returning the process exit code (0 = success). `main.rs` only parses and dispatches;
//! all behavior lives here.

pub mod hook;
pub mod lint;
pub mod lint_hook;
pub mod model;
pub mod prune;
pub mod trigger;

/// Shared stub body: report that the command is not built yet and return exit code 2.
pub(crate) fn not_implemented(cmd: &str) -> anyhow::Result<i32> {
    eprintln!("aptitude {cmd}: not implemented yet");
    Ok(2)
}
