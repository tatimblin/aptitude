//! `aptitude profile`: what steering costs, and what the agent actually uses.
//!
//! Without session logs it is the static view of the steering model: each source, its load
//! mode and its token cost. With logs it adds measured columns: how often each file loaded,
//! each skill was listed and invoked, and each skill file was opened. Counts only, no
//! judgments.
//!
//! Data: the user's own sessions for the repo and aptitude's runs (ledger, or a fallback scan
//! of sessions whose cwd is inside the repo). See [`collect`].

pub mod annotate;
pub mod attrib;
pub mod collect;
pub mod findings;
pub mod flame;
pub mod measure;
pub mod pprof;
pub mod render;
pub mod session;

pub use measure::{Profile, VERSION};

#[cfg(test)]
mod tests;
