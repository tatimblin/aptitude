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

