//! Implementations of the subcommands (`lint`, `run`, `analyze`, `profile`) and the hook entry point.
//!
//! Each submodule defines its clap `Args` struct and `run(&Args) -> anyhow::Result<i32>`,
//! returning the process exit code (0 = success). `main.rs` only parses and dispatches;
//! all behavior lives here. `run`'s steering modes live in [`crate::run`].

pub mod hook;
pub mod lint;
pub mod lint_hook;
pub mod profile;
pub mod run;

/// The steering config for `root`, with the repo's test fixture directories excluded:
/// fixtures are sample projects for tests, not this repo's steering.
pub fn steering_config(
    root: &std::path::Path,
    cfg: &crate::steering::SteeringConfig,
) -> crate::steering::SteeringConfig {
    let mut out = cfg.clone();
    let config = crate::config::Config::discover(root).map(|(c, _)| c).unwrap_or_default();
    out.exclude.extend(crate::experiment::coverage::fixture_excludes(root, &config));
    out
}
