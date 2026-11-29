//! Isolated per-test working directories.
//!
//! Placeholder: the fixture copy, transforms, and cleanup-on-drop behavior
//! are not implemented yet.

use std::path::PathBuf;

/// A prepared, isolated working directory for one test run.
///
/// Placeholder; carries no state yet.
#[derive(Debug)]
pub struct Workspace;

/// A change applied to a fixture copy before the agent runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transform {
    /// Remove the file at this path (relative to the workspace root).
    Remove(PathBuf),
    /// Replace the file at this path with the given contents.
    Replace(PathBuf, String),
}
