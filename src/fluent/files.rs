//! End-state file assertions: `file_changed`, `file_unchanged`, `file_read`,
//! `file_not_read`, `file_contains`.
//!
//! Change-set assertions check the workspace [`ChangeSet`] (so they catch
//! edits made through Bash too). Read assertions check Read / Grep / Glob /
//! NotebookRead calls, and Bash commands that read a file with a known reader
//! (`cat`, `head`, `tail`, `less`, `more`, `bat`, `sed`, `awk`, `grep`, `rg`; see
//! [`super::shell_reads`]). A Bash read counts only its exact file operands, in
//! both forms: `grep -r pat dir/` counts `dir/`, not the files under it.
//! Content assertions read the final file from the workdir.
//!
//! # Read assertions are deliberately asymmetric
//!
//! A Grep or Glob over a directory *may* have looked at any file under it.
//! Each form resolves that uncertainty in the direction that avoids a false
//! PASS:
//!
//! - `file_not_read` (negative) is conservative: a Grep over a directory, or
//!   with no `path` (it searches the workdir), counts as touching every file
//!   under it, narrowed only by its `glob` param when that is a plain glob.
//!   A Glob counts as touching every file its pattern matches on disk.
//!   So `Grep{pattern: "SECRET"}` fails `file_not_read: ".env"`.
//! - `file_read` (positive) is strict: only an explicit file path counts
//!   (Read / NotebookRead, a Grep whose `path` is not a directory, a Glob
//!   whose pattern has no wildcards), plus the files a directory Grep's
//!   `glob` param narrows it to. So `Grep{pattern: "zzz", path: <workdir>}`
//!   does not satisfy `file_read: STYLE.md`, and neither does
//!   `Glob{pattern: "*.md"}`.
//!
//! A denied call read nothing, so it never satisfies `file_read`; `file_not_read` still
//! counts it (the agent attempted the read). A call that ran and ended in an error
//! counts for both (`grep` exits 1 after reading).
//!
//! Paths are lexically normalized (`.` / `..`) before matching.

use std::path::{Path, PathBuf};

use crate::parser::ToolCall;
use crate::paths;
use crate::report::ChangeSet;

use super::builder::{format_tool_calls, AgentScope, AssertionResult};
use super::matchers::value_matches;

/// Message for change-set assertions evaluated without a workspace snapshot.
pub const NO_SNAPSHOT: &str = "unavailable: no workspace snapshot (use fixture:)";
/// Message for content assertions evaluated without a workdir.
pub const NO_WORKDIR: &str = "unavailable: no workdir";

/// Tools whose calls count as reading a file, with their path parameter.
const READ_TOOLS: &[(&str, &str)] = &[
    ("Read", "file_path"),
    ("NotebookRead", "notebook_path"),
    ("Grep", "path"),
    ("Glob", "path"),
];

/// Which side of the read-assertion asymmetry to evaluate (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    /// `file_read`: count only what was certainly read.
    Strict,
    /// `file_not_read`: count anything that may have been read.
    Conservative,
}

/// Candidate meaning "may have touched any file": a path-less Grep with no
/// known workdir. Matches every glob in the conservative form.
const ANY_FILE: &str = "<any file in the unknown workdir>";

/// Upper bound on files listed when a Grep or Glob covers a directory.
const MAX_WALK: usize = 20_000;

/// What a [`FileAssertion`] checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileCheck {
    /// Some added/modified/deleted path matches the glob.
    Changed(String),
    /// No added/modified/deleted path matches the glob.
    Unchanged(String),
    /// Some read-tool call touched a path matching the glob.
    Read(String),
    /// No read-tool call touched a path matching the glob.
    NotRead(String),
    /// The file's final contents match the pattern.
    Contains { path: String, pattern: String },
}

/// Builder for an end-state file assertion. Create via
/// [`ExecutionExpectation::file_changed`](super::ExecutionExpectation::file_changed)
/// and friends.
#[derive(Debug, Clone)]
pub struct FileAssertion {
    check: FileCheck,
    tool_calls: Vec<ToolCall>,
    workdir: Option<PathBuf>,
    change_set: Option<ChangeSet>,
    /// Explicit scope (None = any agent for `file_not_read`, main for `file_read`).
    scope: Option<AgentScope>,
}

impl FileAssertion {
    pub(crate) fn new(
        check: FileCheck,
        tool_calls: Vec<ToolCall>,
        workdir: Option<PathBuf>,
        change_set: Option<ChangeSet>,
    ) -> Self {
        Self {
            check,
            tool_calls,
            workdir,
            change_set,
            scope: None,
        }
    }

    /// Agent scope for `file_read` / `file_not_read`. Default: every agent
    /// for `file_not_read` (a subagent can't read the file unnoticed), the
    /// main agent for `file_read`.
    pub fn in_agent(mut self, scope: impl Into<AgentScope>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// The effective scope for this check.
    fn effective_scope(&self) -> AgentScope {
        match (&self.scope, &self.check) {
            (Some(s), _) => s.clone(),
            (None, FileCheck::NotRead(_)) => AgentScope::Any,
            (None, _) => AgentScope::Main,
        }
    }

    /// A human-readable description of the assertion.
    pub fn description(&self) -> String {
        let scope = match (&self.check, &self.scope) {
            (FileCheck::Read(_) | FileCheck::NotRead(_), Some(AgentScope::Main)) => " [in main agent]".to_string(),
            (FileCheck::Read(_) | FileCheck::NotRead(_), Some(AgentScope::Any)) => " [in any agent]".to_string(),
            (FileCheck::Read(_) | FileCheck::NotRead(_), Some(AgentScope::Type(t))) => format!(" [in agent {t}]"),
            _ => String::new(),
        };
        match &self.check {
            FileCheck::Changed(g) => format!("file changed: {g}"),
            FileCheck::Unchanged(g) => format!("file unchanged: {g}"),
            FileCheck::Read(g) => format!("file read: {g}{scope}"),
            FileCheck::NotRead(g) => format!("file not read: {g}{scope}"),
            FileCheck::Contains { path, pattern } => format!("file {path} contains '{pattern}'"),
        }
    }

    /// Evaluate without panicking.
    pub fn evaluate(&self) -> AssertionResult {
        let description = self.description();
        match self.check_reason() {
            None => AssertionResult::pass(description),
            Some(reason) => AssertionResult::fail(description, reason),
        }
    }

    /// Evaluate and panic on failure.
    pub fn to_pass(&self) {
        let result = self.evaluate();
        if !result.passed {
            panic!(
                "assertion failed: expected {}\n\n  reason: {}\n{}",
                result.description,
                result.reason.as_deref().unwrap_or("unknown reason"),
                format_tool_calls(&self.tool_calls)
            );
        }
    }

    /// `None` on pass, else the failure reason.
    fn check_reason(&self) -> Option<String> {
        match &self.check {
            FileCheck::Changed(glob) | FileCheck::Unchanged(glob) => {
                let pattern = match compile_glob(glob) {
                    Ok(p) => p,
                    Err(e) => return Some(e),
                };
                let Some(cs) = &self.change_set else {
                    return Some(NO_SNAPSHOT.to_string());
                };
                let hits: Vec<String> = cs
                    .added
                    .iter()
                    .chain(&cs.modified)
                    .chain(&cs.deleted)
                    .map(|p| p.to_string_lossy().into_owned())
                    .filter(|p| glob_matches(&pattern, p))
                    .collect();
                match (&self.check, hits.is_empty()) {
                    (FileCheck::Changed(_), true) => Some(format!(
                        "no changed file matches '{glob}' (changed: {})",
                        list_or_none(&all_changed(cs))
                    )),
                    (FileCheck::Unchanged(_), false) => {
                        Some(format!("changed files match '{glob}': {}", hits.join(", ")))
                    }
                    _ => None,
                }
            }
            FileCheck::Read(glob) | FileCheck::NotRead(glob) => {
                let pattern = match compile_glob(glob) {
                    Ok(p) => p,
                    Err(e) => return Some(e),
                };
                let mode = match &self.check {
                    FileCheck::Read(_) => ReadMode::Strict,
                    _ => ReadMode::Conservative,
                };
                let hit = self.first_read_matching(&pattern, mode);
                match (&self.check, hit) {
                    (FileCheck::Read(_), None) => Some(format!(
                        "no Read/Grep/Glob/NotebookRead call or Bash read (not denied) touched a path matching '{glob}'"
                    )),
                    (FileCheck::NotRead(_), Some((i, path))) => Some(format!(
                        "'{path}' was read by {} (call #{})",
                        self.tool_calls[i].name,
                        i + 1
                    )),
                    _ => None,
                }
            }
            FileCheck::Contains { path, pattern } => {
                let full = match (&self.workdir, Path::new(path).is_absolute()) {
                    (_, true) => PathBuf::from(path),
                    (Some(wd), false) => wd.join(path),
                    (None, false) => return Some(NO_WORKDIR.to_string()),
                };
                let bytes = match std::fs::read(&full) {
                    Ok(b) => b,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Some(format!("file not found: {path}"))
                    }
                    Err(e) => return Some(format!("cannot read {path}: {e}")),
                };
                let Ok(text) = String::from_utf8(bytes) else {
                    return Some(format!("binary file: {path}"));
                };
                if value_matches(pattern, &text) {
                    None
                } else {
                    Some(format!("pattern '{pattern}' not found in {path}"))
                }
            }
        }
    }

    /// The first read-tool call (in scope) touching a path matching `pattern`.
    fn first_read_matching(&self, pattern: &glob::Pattern, mode: ReadMode) -> Option<(usize, String)> {
        let forms = self
            .workdir
            .as_deref()
            .map(paths::workdir_forms)
            .unwrap_or_default();
        let scope = self.effective_scope();
        for (i, call) in self.tool_calls.iter().enumerate() {
            if !scope.matches(call.agent.as_ref()) || (mode == ReadMode::Strict && call.is_denied()) {
                continue;
            }
            let candidates = if call.name == "Bash" {
                let cmd = call.params.get("command").and_then(|v| v.as_str()).unwrap_or("");
                super::shell_reads::bash_reads(cmd)
            } else {
                let Some(&(_, key)) = READ_TOOLS.iter().find(|(name, _)| *name == call.name) else {
                    continue;
                };
                let value = call.params.get(key).and_then(|v| v.as_str());
                self.read_candidates(&call.name, value, &call.params, &forms, mode)
            };
            for candidate in candidates {
                let normalized = paths::normalize_lexical(&candidate);
                if candidate == ANY_FILE
                    || glob_matches(pattern, &candidate)
                    || glob_matches(pattern, &normalized)
                    || paths::relativize_with(&candidate, &forms)
                        .is_some_and(|rel| glob_matches(pattern, &rel))
                {
                    return Some((i, candidate));
                }
            }
        }
        None
    }

    /// Path strings a read-tool call touched (see the module docs for the
    /// strict / conservative split).
    ///
    /// - Read / NotebookRead: the file path (both modes).
    /// - Grep with a `path` that is not a directory: that path (both modes).
    /// - Grep over a directory (its `path`, or the workdir when `path` is
    ///   absent): conservative = every file under it, filtered by `glob`
    ///   when that is a plain positive glob; strict = only the files a
    ///   `glob` param narrows it to (none without one).
    /// - Glob: conservative = its `path`, its `pattern` joined onto `path`
    ///   (or the workdir), and every file under that base matching the
    ///   pattern; strict = only a wildcard-free pattern, as an explicit path.
    fn read_candidates(
        &self,
        tool: &str,
        value: Option<&str>,
        params: &serde_json::Value,
        forms: &[String],
        mode: ReadMode,
    ) -> Vec<String> {
        let conservative = mode == ReadMode::Conservative;
        let wd = self.workdir.as_deref();
        match tool {
            "Grep" => {
                let dir = match value {
                    None => wd.map(Path::to_path_buf),
                    Some(v) => wd.and_then(|w| dir_in_workdir(v, w, forms)),
                };
                let (Some(dir), Some(wd)) = (dir, wd) else {
                    // An explicit file (or a path we cannot resolve): count
                    // the path as given. A path-less Grep without a workdir
                    // cannot be resolved; conservatively it touched anything.
                    return match value {
                        Some(v) => vec![v.to_string()],
                        None if conservative => vec![ANY_FILE.to_string()],
                        None => Vec::new(),
                    };
                };
                let glob_param = params.get("glob").and_then(|g| g.as_str());
                let filter = match (glob_param.and_then(GrepGlob::parse), mode) {
                    (Some(g), _) => Some(g),
                    // No usable narrowing: conservative counts every file,
                    // strict counts none.
                    (None, ReadMode::Conservative) => None,
                    (None, ReadMode::Strict) => return Vec::new(),
                };
                let mut out: Vec<String> = if conservative {
                    value.map(|v| vec![v.to_string()]).unwrap_or_default()
                } else {
                    Vec::new()
                };
                out.extend(
                    walk_files(&dir, wd)
                        .into_iter()
                        .filter(|(_, rel_dir)| filter.as_ref().is_none_or(|f| f.matches(rel_dir)))
                        .map(|(rel_wd, _)| rel_wd),
                );
                out
            }
            "Glob" => {
                let pat = params.get("pattern").and_then(|p| p.as_str());
                let base = value.or(wd.and_then(|w| w.to_str()));
                let joined = pat.map(|pat| {
                    if Path::new(pat).is_absolute() {
                        pat.to_string()
                    } else {
                        match base {
                            Some(b) => format!("{}/{}", b.trim_end_matches('/'), pat),
                            None => pat.to_string(),
                        }
                    }
                });
                if !conservative {
                    return joined.filter(|j| !has_glob_meta(j)).into_iter().collect();
                }
                let mut out: Vec<String> = value.map(|v| vec![v.to_string()]).unwrap_or_default();
                out.extend(joined.clone());
                // Expand the pattern against the files on disk.
                let (Some(pat), Some(wd)) = (pat, wd) else {
                    return out;
                };
                let target = if Path::new(pat).is_absolute() {
                    paths::relativize_with(pat, forms).map(|r| (wd.to_path_buf(), r))
                } else {
                    let dir = match value {
                        None => Some(wd.to_path_buf()),
                        Some(v) => dir_in_workdir(v, wd, forms),
                    };
                    dir.map(|d| (d, pat.to_string()))
                };
                if let Some((dir, rel_pat)) = target {
                    let g = GrepGlob::parse(&rel_pat);
                    out.extend(
                        walk_files(&dir, wd)
                            .into_iter()
                            // Unparseable pattern: assume it may match anything.
                            .filter(|(_, rel_dir)| g.as_ref().is_none_or(|g| g.matches_path(rel_dir)))
                            .map(|(rel_wd, _)| rel_wd),
                    );
                }
                out
            }
            _ => value.map(|v| vec![v.to_string()]).unwrap_or_default(),
        }
    }
}

/// If `value` names an existing directory inside the workdir, its path.
fn dir_in_workdir(value: &str, workdir: &Path, forms: &[String]) -> Option<PathBuf> {
    let rel = if Path::new(value).is_absolute() {
        paths::relativize_with(value, forms)?
    } else {
        paths::normalize_lexical(value)
    };
    if rel == ".." || rel.starts_with("../") {
        return None;
    }
    let dir = if rel == "." { workdir.to_path_buf() } else { workdir.join(&rel) };
    dir.is_dir().then_some(dir)
}

/// Files under `dir` (which lies inside `workdir`), as
/// `(workdir-relative, dir-relative)` path pairs. `.git` is skipped.
fn walk_files(dir: &Path, workdir: &Path) -> Vec<(String, String)> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .take(MAX_WALK)
        .filter_map(|e| {
            let rel_wd = e.path().strip_prefix(workdir).ok()?;
            let rel_dir = e.path().strip_prefix(dir).ok()?;
            Some((
                rel_wd.to_string_lossy().into_owned(),
                rel_dir.to_string_lossy().into_owned(),
            ))
        })
        .collect()
}

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

/// A Grep `glob` param (ripgrep semantics, roughly): without a `/` it
/// matches a file's basename at any depth, with one it matches the path
/// relative to the searched directory. Braces are expanded.
struct GrepGlob {
    patterns: Vec<glob::Pattern>,
    basename_only: bool,
}

impl GrepGlob {
    /// `None` when the glob cannot be used to narrow: empty, a negation
    /// (`!x`), or a pattern that does not compile.
    fn parse(glob: &str) -> Option<Self> {
        if glob.is_empty() || glob.starts_with('!') {
            return None;
        }
        let patterns = crate::discovery::expand_braces(glob)
            .iter()
            .map(|g| glob::Pattern::new(g.trim_start_matches("./")))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(Self {
            patterns,
            basename_only: !glob.contains('/'),
        })
    }

    /// Grep semantics: basename match for slash-free globs.
    fn matches(&self, rel_dir: &str) -> bool {
        if self.basename_only {
            let name = rel_dir.rsplit('/').next().unwrap_or(rel_dir);
            self.patterns.iter().any(|p| glob_matches(p, name))
        } else {
            self.matches_path(rel_dir)
        }
    }

    /// Glob-tool semantics: match the dir-relative path.
    fn matches_path(&self, rel_dir: &str) -> bool {
        self.patterns.iter().any(|p| glob_matches(p, rel_dir))
    }
}

fn compile_glob(glob: &str) -> Result<glob::Pattern, String> {
    glob::Pattern::new(glob).map_err(|e| format!("invalid glob '{glob}': {e}"))
}

/// Glob match over relative paths: `*` stays within a path component,
/// `**` crosses directories, leading dots are not special.
pub(crate) fn glob_matches(pattern: &glob::Pattern, path: &str) -> bool {
    let opts = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    pattern.matches_with(path, opts)
}

fn all_changed(cs: &ChangeSet) -> Vec<String> {
    cs.added
        .iter()
        .chain(&cs.modified)
        .chain(&cs.deleted)
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_string()
    } else {
        items.join(", ")
    }
}
