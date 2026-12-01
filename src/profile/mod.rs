//! `aptitude profile`: a measured profile of how steering is used, from session logs.
//!
//! Like pprof for context: it counts what loaded, which skills were listed and invoked,
//! which skill files were opened, and (optionally) which SKILL.md sections' names show up in
//! tool calls. All measurements, no judgments; ordering and row limits are flags.
//!
//! Data: the user's own sessions for the repo and aptitude's runs (ledger, or a fallback scan
//! of aptitude temp-workspace sessions). See [`collect`].

pub mod collect;
pub mod measure;
pub mod pprof;
pub mod render;
pub mod session;

pub use measure::{Profile, VERSION};

#[cfg(test)]
mod tests;
