//! Steering coverage: which aptitude tests exercise which steering sources (through the
//! tests' `context:` paths). Needs no agent runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Map from steering source to the tests that cover it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// Repo-relative steering source path → tests whose `context:` lists it (or a fixture
    /// copy of it).
    pub by_source: BTreeMap<PathBuf, Vec<TestRef>>,
}

impl Coverage {
    /// Tests covering the repo-relative source `path`; empty if none.
    pub fn covers(&self, path: &Path) -> &[TestRef] {
        self.by_source.get(path).map(Vec::as_slice).unwrap_or(&[])
    }

    /// True if at least one test covers at least one source (some `TestRef` exists).
    pub fn has_tests(&self) -> bool {
        self.by_source.values().any(|v| !v.is_empty())
    }
}

/// A pointer to one aptitude test.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TestRef {
    /// Repo-relative path of the test YAML file.
    pub test_path: PathBuf,
    /// The test's `name:`.
    pub name: String,
}
