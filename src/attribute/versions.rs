//! The version of a steering file a session saw, and how its line numbers map onto the
//! working tree's.
//!
//! The text a session saw, best source first:
//! 1. logged: the `instructions` / `nested_memory` content, the injected SKILL.md body, or
//!    a successful `Read`'s result (a slice of the file for a ranged read);
//! 2. git, exact: a commit whose blob of the path has the logged content's hash;
//! 3. git, by time (`via: git-time`, an inference): when nothing was logged, the file as of
//!    the newest commit before the session began, unless the working-tree file was last
//!    modified before the session began (then it is the working tree's).
//!
//! Lines map old → current through a line diff (longest common subsequence): an unchanged
//! line maps exactly; a changed or deleted line maps to nothing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where a version's text came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Via {
    /// Logged in the session.
    Logged,
    /// A commit whose blob matches the logged content's hash.
    GitHash,
    /// The newest commit before the session began: an inference.
    GitTime,
}

/// For each line of `old` (0-based), the 1-based line of `new` it is unchanged as, or
/// `None` when it changed or was deleted. Lines compare without trailing whitespace.
pub fn line_map(old: &[&str], new: &[&str]) -> Vec<Option<u32>> {
    let o: Vec<&str> = old.iter().map(|l| l.trim_end()).collect();
    let n: Vec<&str> = new.iter().map(|l| l.trim_end()).collect();
    let mut out = vec![None; o.len()];
    // Common prefix and suffix first: most edits are local.
    let mut pre = 0;
    while pre < o.len() && pre < n.len() && o[pre] == n[pre] {
        out[pre] = Some(pre as u32 + 1);
        pre += 1;
    }
    let mut suf = 0;
    while suf < o.len() - pre && suf < n.len() - pre && o[o.len() - 1 - suf] == n[n.len() - 1 - suf] {
        out[o.len() - 1 - suf] = Some((n.len() - suf) as u32);
        suf += 1;
    }
    let (a, b) = (&o[pre..o.len() - suf], &n[pre..n.len() - suf]);
    if a.is_empty() || b.is_empty() {
        return out;
    }
    // LCS table over the middle: lcs[i][j] = LCS of a[i..], b[j..].
    let w = b.len() + 1;
    let mut lcs = vec![0u32; (a.len() + 1) * w];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i * w + j] = if a[i] == b[j] { lcs[(i + 1) * w + j + 1] + 1 } else { lcs[(i + 1) * w + j].max(lcs[i * w + j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out[pre + i] = Some((pre + j) as u32 + 1);
            i += 1;
            j += 1;
        } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Seconds since the epoch of an ISO 8601 UTC timestamp (`2026-11-01T00:00:01.000Z`).
pub fn epoch(ts: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| ts.get(r).and_then(|s| s.parse::<i64>().ok());
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// How many commits of a file's history are searched for a matching blob.
const HASH_SEARCH: usize = 100;

/// A repo's git history of steering files, read lazily and cached.
pub struct History {
    root: PathBuf,
    /// Path → `(commit time, sha)`, newest first.
    logs: HashMap<String, Vec<(i64, String)>>,
    /// `(sha, path)` → the blob's text.
    blobs: HashMap<(String, String), Option<String>>,
}

impl History {
    /// The history of the repo at `root` (none when it is not a git repo).
    pub fn new(root: &Path) -> Self {
        History { root: root.to_path_buf(), logs: HashMap::new(), blobs: HashMap::new() }
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        let out = Command::new("git").arg("-C").arg(&self.root).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn revs(&mut self, path: &str) -> &[(i64, String)] {
        if !self.logs.contains_key(path) {
            let v = self
                .git(&["log", "--format=%ct %H", "--", path])
                .map(|t| {
                    t.lines()
                        .filter_map(|l| {
                            let (ct, sha) = l.split_once(' ')?;
                            Some((ct.parse().ok()?, sha.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.logs.insert(path.to_string(), v);
        }
        &self.logs[path]
    }

    fn blob(&mut self, sha: &str, path: &str) -> Option<String> {
        let key = (sha.to_string(), path.to_string());
        if !self.blobs.contains_key(&key) {
            let t = self.git(&["show", &format!("{sha}:{path}")]);
            self.blobs.insert(key.clone(), t);
        }
        self.blobs[&key].clone()
    }

    /// The text of `path` in the newest commit at or before `epoch`.
    pub fn at(&mut self, path: &str, epoch: i64) -> Option<String> {
        let sha = self.revs(path).iter().find(|(t, _)| *t <= epoch)?.1.clone();
        self.blob(&sha, path)
    }

    /// The text of `path` in a recent commit whose `hash_of` is `hash`.
    pub fn with_hash(&mut self, path: &str, hash: u64, hash_of: impl Fn(&str) -> u64) -> Option<String> {
        let shas: Vec<String> = self.revs(path).iter().take(HASH_SEARCH).map(|(_, s)| s.clone()).collect();
        shas.into_iter().find_map(|sha| self.blob(&sha, path).filter(|t| hash_of(t) == hash))
    }
}

/// A SKILL.md version a session logged as its body (`body`, [`crate::profile::session::text_hash`]
/// of it `hash`; the injected text has no frontmatter), numbered as a file: the whole file
/// of the commit whose body it is (start 1), else the body starting after the working
/// tree's frontmatter (`current`, an inference). Returns `(text, 1-based first line)`.
/// Shared by `profile` and run evidence, so both name the same old line.
pub fn skill_version(history: &mut History, path: &str, hash: u64, body: &str, current: &str) -> (String, u32) {
    use crate::profile::session::{skill_body, text_hash};
    if let Some(full) = history.with_hash(path, hash, |t| text_hash(skill_body(t))) {
        return (full, 1);
    }
    let cur_body = skill_body(current);
    let start = current.find(cur_body).filter(|_| !cur_body.is_empty()).map_or(0, |i| current[..i].lines().count());
    (body.to_string(), start as u32 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<&str> {
        s.lines().collect()
    }

    #[test]
    fn unchanged_lines_map_and_changed_ones_do_not() {
        let old = lines("# T\na\nb\nc\nd");
        assert_eq!(line_map(&old, &old), [Some(1), Some(2), Some(3), Some(4), Some(5)]);
        // A line inserted above: everything below shifts by one.
        let new = lines("# T\nnew\na\nb\nc\nd");
        assert_eq!(line_map(&old, &new), [Some(1), Some(3), Some(4), Some(5), Some(6)]);
        // A line deleted and one changed.
        let new = lines("# T\na\nC\nd");
        assert_eq!(line_map(&old, &new), [Some(1), Some(2), None, None, Some(4)]);
        // Trailing whitespace never counts.
        assert_eq!(line_map(&lines("a  \nb"), &lines("a\nb")), [Some(1), Some(2)]);
        assert_eq!(line_map(&[], &lines("a")), Vec::<Option<u32>>::new());
        assert_eq!(line_map(&lines("a"), &[]), [None]);
    }

    #[test]
    fn epochs() {
        assert_eq!(epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch("2026-11-01T00:00:01.000Z"), Some(1_793_491_201));
        assert_eq!(epoch("2000-03-01T12:00:00Z"), Some(951_912_000));
        assert_eq!(epoch("nope"), None);
    }
}
