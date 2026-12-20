//! Implementations of the subcommands (`lint`, `run`, `analyze`, `profile`, `flamegraph`) and the hook entry point.
//!
//! Each submodule defines its clap `Args` struct and `run(&Args) -> anyhow::Result<i32>`,
//! returning the process exit code (0 = success). `main.rs` only parses and dispatches;
//! all behavior lives here. `run`'s steering modes live in [`crate::run`].

pub mod flamegraph;
pub mod hook;
pub mod lint;
pub mod lint_hook;
pub mod profile;
pub mod run;

