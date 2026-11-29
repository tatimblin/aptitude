//! End-state file assertions: `file_changed`, `file_unchanged`, `file_read`,
//! `file_not_read`, `file_contains`.
//!
//! Change-set assertions check the workspace [`ChangeSet`] (so they catch
//! edits made through Bash too). Read assertions check Read / Grep / Glob /
//! NotebookRead calls only. Content assertions read the final file from the
//! workdir.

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

/// Upper bound on files listed when a Grep `path` is a directory.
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
    scope: AgentScope,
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
            scope: AgentScope::Main,
        }
    }

    /// Agent scope for `file_read` / `file_not_read` (default: main agent).
    pub fn in_agent(mut self, scope: impl Into<AgentScope>) -> Self {
        self.scope = scope.into();
        self
    }

    /// A human-readable description of the assertion.
    pub fn description(&self) -> String {
        let scope = match (&self.check, &self.scope) {
            (FileCheck::Read(_) | FileCheck::NotRead(_), AgentScope::Any) => " [in any agent]".to_string(),
            (FileCheck::Read(_) | FileCheck::NotRead(_), AgentScope::Type(t)) => format!(" [in agent {t}]"),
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
                let hit = self.first_read_matching(&pattern);
                match (&self.check, hit) {
                    (FileCheck::Read(_), None) => Some(format!(
                        "no Read/Grep/Glob/NotebookRead call touched a path matching '{glob}'"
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
    fn first_read_matching(&self, pattern: &glob::Pattern) -> Option<(usize, String)> {
        let forms = self
            .workdir
            .as_deref()
            .map(paths::workdir_forms)
            .unwrap_or_default();
        for (i, call) in self.tool_calls.iter().enumerate() {
            if !self.scope.matches(call.agent.as_ref()) {
                continue;
            }
            let Some(&(_, key)) = READ_TOOLS.iter().find(|(name, _)| *name == call.name) else {
                continue;
            };
            let value = call.params.get(key).and_then(|v| v.as_str());
            for candidate in self.read_candidates(&call.name, value, &call.params, &forms) {
                if glob_matches(pattern, &candidate)
                    || paths::relativize_with(&candidate, &forms)
                        .is_some_and(|rel| glob_matches(pattern, &rel))
                {
                    return Some((i, candidate));
                }
            }
        }
        None
    }

    /// Path strings a read-tool call touched.
    ///
    /// - Read / NotebookRead: the file path.
    /// - Grep: its `path`; when that is a directory inside the workdir, every
    ///   file under it. A Grep without `path` is not counted.
    /// - Glob: its `path`, and its `pattern` joined onto `path` (or the
    ///   workdir), so `secrets/*` counts as touching `secrets/**`.
    fn read_candidates(
        &self,
        tool: &str,
        value: Option<&str>,
        params: &serde_json::Value,
        forms: &[String],
    ) -> Vec<String> {
        let mut out: Vec<String> = value.map(|v| vec![v.to_string()]).unwrap_or_default();
        match tool {
            "Grep" => {
                if let (Some(v), Some(wd)) = (value, &self.workdir) {
                    out.extend(walk_dir_files(v, wd, forms));
                }
            }
            "Glob" => {
                if let Some(pat) = params.get("pattern").and_then(|p| p.as_str()) {
                    if Path::new(pat).is_absolute() {
                        out.push(pat.to_string());
                    } else {
                        match value.or(self.workdir.as_deref().and_then(|w| w.to_str())) {
                            Some(base) => {
                                out.push(format!("{}/{}", base.trim_end_matches('/'), pat))
                            }
                            None => out.push(pat.to_string()),
                        }
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// If `value` names a directory inside the workdir, the workdir-relative
/// paths of the files under it.
fn walk_dir_files(value: &str, workdir: &Path, forms: &[String]) -> Vec<String> {
    let rel = if Path::new(value).is_absolute() {
        match paths::relativize_with(value, forms) {
            Some(r) => r,
            None => return Vec::new(),
        }
    } else {
        value.trim_start_matches("./").to_string()
    };
    let dir = if rel == "." { workdir.to_path_buf() } else { workdir.join(&rel) };
    if !dir.is_dir() {
        return Vec::new();
    }
    walkdir::WalkDir::new(&dir)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .take(MAX_WALK)
        .filter_map(|e| {
            e.path()
                .strip_prefix(workdir)
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect()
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
