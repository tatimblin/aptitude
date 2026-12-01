//! What `aptitude run` does beyond running one YAML test:
//!
//! - [`variant`]: `--without <item>`, the three-arm comparison (as-is, without context,
//!   without the item) on the stats vocabulary, with ledger reuse.
//! - [`triggers`]: trigger files (`tests/<skill>/triggers.yaml`) as a test kind, with rate
//!   thresholds.
//! - [`changed`]: `--changed[=<ref>]`, the tests and trigger files covering changed steering.

pub mod changed;
pub mod triggers;
pub mod variant;
