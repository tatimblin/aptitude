//! Implementations of the steering subcommands (`model`, `lint`, `prune`, `trigger`, `check`,
//! `hook`, `profile`).
//!
//! Each submodule defines its clap `Args` struct and `run(&Args) -> anyhow::Result<i32>`,
//! returning the process exit code (0 = success). `main.rs` only parses and dispatches;
//! all behavior lives here.

#[cfg(feature = "yaml")]
pub mod behavior_diff;
pub mod check;
pub mod hook;
pub mod lint;
pub mod lint_hook;
pub mod model;
pub mod profile;
pub mod prune;
pub mod trigger;

/// The steering config for `root`, with the repo's test fixture directories excluded:
/// fixtures are sample projects for tests, not this repo's steering.
pub(crate) fn steering_config(
    root: &std::path::Path,
    cfg: &crate::steering::SteeringConfig,
) -> crate::steering::SteeringConfig {
    let mut out = cfg.clone();
    #[cfg(feature = "yaml")]
    {
        let config = crate::config::Config::discover(root).map(|(c, _)| c).unwrap_or_default();
        out.exclude.extend(crate::experiment::coverage::fixture_excludes(root, &config));
    }
    #[cfg(not(feature = "yaml"))]
    let _ = root;
    out
}
