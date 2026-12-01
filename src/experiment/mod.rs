//! Experiment plumbing: mapping tests to the repo steering they exercise ([`coverage`]) and
//! building the workspace variant without one item ([`edit`]), for `aptitude run --without`.

pub mod coverage;
pub mod edit;
