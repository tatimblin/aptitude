//! Experiment plumbing: mapping tests to the repo steering they exercise
//! ([`coverage`]), turning typed edits into workspace variants ([`edit`]), and
//! the single-item removal experiment behind `aptitude prune` ([`prune`]).
//!
//! See `docs/design/steering-lint.md` sections 2.1 and 7.

pub mod coverage;
pub mod edit;
pub mod prune;
