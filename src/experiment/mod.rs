//! Experiment plumbing: mapping tests to the repo steering they exercise
//! ([`coverage`]) and turning typed edits into workspace variants ([`edit`]).
//!
//! See `docs/design/steering-lint.md` sections 2.1 and 7.

pub mod coverage;
pub mod edit;
