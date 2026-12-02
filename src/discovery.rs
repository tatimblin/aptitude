//! Test file discovery using glob patterns and walkdir.

use anyhow::Result;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::config::Config;

/// Discover test files in a directory according to config.
pub fn discover_tests(dir: &Path, config: &Config) -> Result<Vec<PathBuf>> {
    let mut tests = Vec::new();

    let walker = if config.recursive {
        WalkDir::new(dir)
    } else {
        WalkDir::new(dir).max_depth(1)
    };

    for entry in walker
        .into_iter()
        .filter_entry(|e| !is_excluded(e.path(), &config.exclude) && !is_agent_worktree(e.path()))
    {
        let entry = entry?;
        let path = entry.path();

        // The config file `.aptitude.yaml` matches the default `*.aptitude.yaml` pattern.
        let is_config = path.file_name().is_some_and(|n| n == ".aptitude.yaml");
        if path.is_file() && !is_config && matches_pattern(path, &config.test_pattern) {
            tests.push(path.to_path_buf());
        }
    }

    tests.sort();
    Ok(tests)
}

/// Check if a file name matches the glob pattern (with brace expansion).
pub(crate) fn matches_pattern(path: &Path, pattern: &str) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };

    // Use glob::Pattern::matches, expanding braces manually since glob::Pattern doesn't support them
    for expanded in expand_braces(pattern) {
        if let Ok(pat) = glob::Pattern::new(&expanded) {
            if pat.matches(file_name) {
                return true;
            }
        }
    }
    false
}

/// Expand brace expressions: "*.{yaml,yml}" -> ["*.yaml", "*.yml"]
pub(crate) fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(start) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some(end) = pattern[start..].find('}') else {
        return vec![pattern.to_string()];
    };

    let prefix = &pattern[..start];
    let suffix = &pattern[start + end + 1..];
    let alternatives = &pattern[start + 1..start + end];

    alternatives
        .split(',')
        .flat_map(|alt| expand_braces(&format!("{prefix}{alt}{suffix}")))
        .collect()
}

/// `.claude/worktrees/` holds agent worktrees: full copies of the repo, not its tests.
fn is_agent_worktree(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "worktrees")
        && path.parent().and_then(Path::file_name).is_some_and(|n| n == ".claude")
}

/// Check if a path contains an excluded directory.
fn is_excluded(path: &Path, excludes: &[String]) -> bool {
    path.components().any(|c| {
        matches!(c, std::path::Component::Normal(name)
            if name.to_str().map_or(false, |s| excludes.iter().any(|e| e == s)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_braces() {
        assert_eq!(expand_braces("*.{yaml,yml}"), vec!["*.yaml", "*.yml"]);
        assert_eq!(expand_braces("*.yaml"), vec!["*.yaml"]);
        assert_eq!(expand_braces("*.{a,b,c}"), vec!["*.a", "*.b", "*.c"]);
    }

    #[test]
    fn test_matches_pattern() {
        assert!(matches_pattern(Path::new("/foo/test.yaml"), "*.{yaml,yml}"));
        assert!(matches_pattern(Path::new("/foo/test.yml"), "*.{yaml,yml}"));
        assert!(!matches_pattern(Path::new("/foo/test.json"), "*.{yaml,yml}"));
        assert!(matches_pattern(Path::new("/foo/my.test.yaml"), "*.test.yaml"));
        assert!(!matches_pattern(Path::new("/foo/test.yaml"), "*.test.yaml"));
    }

    #[test]
    fn config_file_is_not_a_test() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".aptitude.yaml"), "extends: [aptitude:facts]\n").unwrap();
        std::fs::write(dir.path().join("a.aptitude.yaml"), "name: a\n").unwrap();
        let config = Config { test_pattern: "*.aptitude.yaml".into(), ..Config::default() };
        let tests = discover_tests(dir.path(), &config).unwrap();
        assert_eq!(tests, vec![dir.path().join("a.aptitude.yaml")]);
    }

    #[test]
    fn agent_worktrees_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join(".claude/worktrees/agent-1");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("a.aptitude.yaml"), "name: a\n").unwrap();
        std::fs::write(dir.path().join("b.aptitude.yaml"), "name: b\n").unwrap();
        let config = Config { test_pattern: "*.aptitude.yaml".into(), ..Config::default() };
        let tests = discover_tests(dir.path(), &config).unwrap();
        assert_eq!(tests, vec![dir.path().join("b.aptitude.yaml")]);
    }

    #[test]
    fn test_is_excluded() {
        let excludes = vec!["target".to_string(), "node_modules".to_string()];
        assert!(is_excluded(Path::new("/project/target/debug"), &excludes));
        assert!(is_excluded(Path::new("/project/node_modules/foo"), &excludes));
        assert!(!is_excluded(Path::new("/project/src/main.rs"), &excludes));
    }
}
