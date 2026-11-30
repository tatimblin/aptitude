//! Inline ignores in steering files:
//!
//! - `<!-- aptitude-ignore <rule>[, <rule>]: <reason> -->` on the line immediately before an
//!   item suppresses those rules' diagnostics for that item (or, if no item starts there, for
//!   that line).
//! - `<!-- aptitude-ignore-file <rule>[, <rule>]: <reason> -->` anywhere in a file suppresses
//!   those rules for the whole file.
//!
//! An ignore without a reason still applies, but produces an info diagnostic
//! [`IGNORE_WITHOUT_REASON`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::diagnostic::{Diagnostic, Layer, Severity};
use crate::steering::SteeringModel;

/// Rule name of the diagnostic for an ignore comment that gives no reason.
pub const IGNORE_WITHOUT_REASON: &str = "ignore-without-reason";

/// One parsed ignore comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoreComment {
    /// 1-based line of the comment.
    pub line: u32,
    /// Rule names it suppresses.
    pub rules: Vec<String>,
    /// The reason after `:`, if any (non-empty).
    pub reason: Option<String>,
    /// True for `aptitude-ignore-file`.
    pub file_level: bool,
}

/// Parse every ignore comment in `content`.
pub fn parse(content: &str) -> Vec<IgnoreComment> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"<!--\s*aptitude-ignore(-file)?\s+([^:]*?)\s*(?::\s*(.*?))?\s*-->").unwrap()
    });
    let mut out = Vec::new();
    for (i, line) in content.lines().enumerate() {
        for c in re.captures_iter(line) {
            let rules: Vec<String> = c[2]
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if rules.is_empty() {
                continue;
            }
            out.push(IgnoreComment {
                line: i as u32 + 1,
                rules,
                reason: c.get(3).map(|m| m.as_str().trim().to_string()).filter(|s| !s.is_empty()),
                file_level: c.get(1).is_some(),
            });
        }
    }
    out
}

/// Drop diagnostics suppressed by ignore comments in the files they point at (read from
/// `model.root`), and, if `report_missing_reason`, add an [`IGNORE_WITHOUT_REASON`] info
/// diagnostic for every reasonless ignore in any model source or diagnostic file.
pub fn apply(model: &SteeringModel, diags: Vec<Diagnostic>, report_missing_reason: bool) -> Vec<Diagnostic> {
    let files: BTreeSet<PathBuf> = model
        .sources
        .iter()
        .map(|s| s.path.clone())
        .chain(diags.iter().map(|d| d.path.clone()))
        .collect();
    let mut comments: BTreeMap<PathBuf, Vec<IgnoreComment>> = BTreeMap::new();
    for f in files {
        if let Ok(content) = std::fs::read_to_string(model.root.join(&f)) {
            let parsed = parse(&content);
            if !parsed.is_empty() {
                comments.insert(f, parsed);
            }
        }
    }

    let mut out: Vec<Diagnostic> =
        diags.into_iter().filter(|d| !suppressed(model, comments.get(&d.path), d)).collect();

    if report_missing_reason {
        for (path, cs) in &comments {
            for c in cs.iter().filter(|c| c.reason.is_none()) {
                let directive = if c.file_level { "aptitude-ignore-file" } else { "aptitude-ignore" };
                out.push(Diagnostic {
                    rule: IGNORE_WITHOUT_REASON.to_string(),
                    severity: Severity::Info,
                    layer: Layer::Fact,
                    origin: "aptitude".to_string(),
                    path: path.clone(),
                    line: c.line,
                    item_id: None,
                    message: format!("`{directive} {}` has no reason; add `: <why>`", c.rules.join(", ")),
                    evidence: Vec::new(),
                    fixes: Vec::new(),
                });
            }
        }
    }
    out
}

fn suppressed(model: &SteeringModel, comments: Option<&Vec<IgnoreComment>>, d: &Diagnostic) -> bool {
    let Some(comments) = comments else { return false };
    comments.iter().filter(|c| c.rules.iter().any(|r| r == &d.rule)).any(|c| {
        if c.file_level {
            return true;
        }
        let target = c.line + 1;
        if d.line == target {
            return true;
        }
        match item_starting_at(model, &d.path, target) {
            Some((id, (start, end))) => {
                d.item_id.as_deref() == Some(id) || (start <= d.line && d.line <= end)
            }
            None => false,
        }
    })
}

fn item_starting_at<'m>(model: &'m SteeringModel, path: &Path, line: u32) -> Option<(&'m str, (u32, u32))> {
    model
        .items
        .iter()
        .find(|i| i.source == path && i.lines.0 == line)
        .map(|i| (i.id.as_str(), i.lines))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steering::{Item, ItemKind};

    #[test]
    fn parses_forms() {
        let c = parse(
            "a\n<!-- aptitude-ignore stale-ref, duplicate: kept on purpose -->\n<!--aptitude-ignore-file budget-->\n<!-- aptitude-ignore x: -->",
        );
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].line, 2);
        assert_eq!(c[0].rules, ["stale-ref", "duplicate"]);
        assert_eq!(c[0].reason.as_deref(), Some("kept on purpose"));
        assert!(!c[0].file_level);
        assert!(c[1].file_level && c[1].reason.is_none() && c[1].rules == ["budget"]);
        assert!(c[2].reason.is_none());
    }

    fn diag(rule: &str, path: &str, line: u32, item: Option<&str>) -> Diagnostic {
        Diagnostic {
            rule: rule.into(),
            severity: Severity::Warning,
            layer: Layer::Fact,
            origin: "o".into(),
            path: path.into(),
            line,
            item_id: item.map(Into::into),
            message: "m".into(),
            evidence: vec![],
            fixes: vec![],
        }
    }

    #[test]
    fn applies_line_item_and_file_ignores() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("CLAUDE.md"),
            "# T\n<!-- aptitude-ignore stale-ref: legacy -->\n- bullet\n  more\n- other\n<!-- aptitude-ignore dup -->\nplain\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("B.md"), "x\n<!-- aptitude-ignore-file budget: big on purpose -->\n").unwrap();
        let model = SteeringModel {
            version: 1,
            root: dir.path().into(),
            sources: vec![],
            items: vec![Item {
                id: "CLAUDE.md#t/1".into(),
                source: "CLAUDE.md".into(),
                lines: (3, 4),
                kind: ItemKind::Bullet,
                section: vec![],
                text: String::new(),
                tokens: 0,
                refs: vec![],
            }],
        };
        let out = apply(
            &model,
            vec![
                diag("stale-ref", "CLAUDE.md", 4, None),               // inside item → ignored
                diag("stale-ref", "CLAUDE.md", 0, Some("CLAUDE.md#t/1")), // by item id → ignored
                diag("stale-ref", "CLAUDE.md", 5, None),               // next item → kept
                diag("duplicate", "CLAUDE.md", 3, None),               // other rule → kept
                diag("dup", "CLAUDE.md", 7, None),                     // plain line → ignored
                diag("budget", "B.md", 0, None),                       // file-level → ignored
                diag("stale-ref", "B.md", 1, None),                    // kept
            ],
            true,
        );
        let kept: Vec<_> = out.iter().map(|d| (d.rule.as_str(), d.path.to_str().unwrap(), d.line)).collect();
        assert_eq!(
            kept,
            [
                ("stale-ref", "CLAUDE.md", 5),
                ("duplicate", "CLAUDE.md", 3),
                ("stale-ref", "B.md", 1),
                (IGNORE_WITHOUT_REASON, "CLAUDE.md", 6),
            ]
        );
        assert_eq!(out[3].severity, Severity::Info);
        assert_eq!(apply(&model, vec![], false).len(), 0);
    }
}
