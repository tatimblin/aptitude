//! What `aptitude run` does beyond running one YAML test:
//!
//! - [`variant`]: `--without <item>`, the three-arm comparison (as-is, without context,
//!   without the item) on the stats vocabulary, with ledger reuse.
//! - [`store`]: the ledger runs `--without` reuses, matched to the steering a run sees.
//! - [`triggers`]: trigger files (`tests/<skill>/triggers.yaml`) as a test kind, with rate
//!   thresholds.
//! - [`changed`]: `--changed[=<ref>]`, the tests and trigger files covering changed steering.
//! - [`plan`]: what a run would start (runs, reused runs, estimated tokens) and the caps.

pub mod changed;
pub mod plan;
pub mod store;
pub mod triggers;
pub mod variant;
