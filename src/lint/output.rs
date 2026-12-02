//! Rendering of a [`LintResult`]: text (grouped by file) and JSON; plus the exit-code policy.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use super::diagnostic::{Diagnostic, Severity};
use super::engine::LintResult;

fn severity_word(s: Severity) -> &'static str {
    match s {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "info",
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 || word == "info" {
        format!("{n} {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Human-readable output: diagnostics grouped by file,
/// `  <line>  <severity>  <rule>  <message>  (<origin>)` with evidence indented beneath,
/// then `N errors, M warnings, K info`.
pub fn render_text(result: &LintResult) -> String {
    let mut by_file: BTreeMap<&Path, Vec<&Diagnostic>> = BTreeMap::new();
    for d in &result.diagnostics {
        by_file.entry(d.path.as_path()).or_default().push(d);
    }
    let mut out = String::new();
    for (path, diags) in by_file {
        let header = if path.as_os_str().is_empty() { "(no file)".to_string() } else { path.display().to_string() };
        let _ = writeln!(out, "{header}");
        let lw = diags.iter().map(|d| d.line.to_string().len()).max().unwrap_or(1);
        let rw = diags.iter().map(|d| d.rule.len()).max().unwrap_or(0);
        for d in diags {
            let _ = writeln!(
                out,
                "  {:>lw$}  {:<7}  {:<rw$}  {}  ({})",
                d.line,
                severity_word(d.severity),
                d.rule,
                d.message,
                d.origin,
            );
            for e in &d.evidence {
                let _ = writeln!(out, "  {:lw$}  {:7}  {:rw$}    {e}", "", "", "");
            }
        }
        out.push('\n');
    }
    let (e, w, i) = result.counts();
    let _ = writeln!(out, "{}, {}, {}", plural(e, "error"), plural(w, "warning"), plural(i, "info"));
    if result.hidden > 0 {
        let shown = result.diagnostics.len();
        let _ = writeln!(
            out,
            "{} new {} ({} pre-existing hidden; --all shows them)",
            shown,
            if shown == 1 { "finding" } else { "findings" },
            result.hidden
        );
    }
    out
}

/// The [`LintResult`] as pretty JSON.
pub fn render_json(result: &LintResult) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(result)?)
}

/// 1 if there is any error, or more than `max_warnings` warnings; else 0.
pub fn exit_code(result: &LintResult, max_warnings: Option<usize>) -> i32 {
    let (errors, warnings, _) = result.counts();
    if errors > 0 || max_warnings.is_some_and(|m| warnings > m) {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::diagnostic::Layer;

    fn d(path: &str, line: u32, rule: &str, sev: Severity) -> Diagnostic {
        Diagnostic {
            rule: rule.into(),
            severity: sev,
            layer: Layer::Fact,
            origin: "aptitude:facts".into(),
            path: path.into(),
            line,
            item_id: Some("i".into()),
            message: format!("{rule} msg"),
            evidence: vec!["same rule as line 4".into()],
        }
    }

    fn result() -> LintResult {
        LintResult {
            diagnostics: vec![
                d("CLAUDE.md", 12, "stale-ref", Severity::Error),
                d("CLAUDE.md", 130, "duplicate", Severity::Warning),
                d("db/CLAUDE.md", 0, "budget", Severity::Info),
            ],
            rules_run: vec![
                ("budget".into(), "aptitude:facts".into(), Severity::Info),
                ("duplicate".into(), "aptitude:facts".into(), Severity::Warning),
                ("stale-ref".into(), "aptitude:facts".into(), Severity::Error),
            ],
            hidden: 0,
        }
    }

    #[test]
    fn text_groups_and_summarizes() {
        let t = render_text(&result());
        assert!(t.starts_with("CLAUDE.md\n   12  error    stale-ref  stale-ref msg  (aptitude:facts)\n"), "{t}");
        assert!(t.contains("same rule as line 4"));
        assert!(t.contains("\ndb/CLAUDE.md\n"));
        assert!(t.ends_with("1 error, 1 warning, 1 info\n"), "{t}");
        assert!(render_text(&LintResult::default()).ends_with("0 errors, 0 warnings, 0 info\n"));
        let mut r = result();
        r.diagnostics.truncate(1);
        r.hidden = 11;
        assert!(render_text(&r).ends_with("1 new finding (11 pre-existing hidden; --all shows them)\n"), "{}", render_text(&r));
    }

    #[test]
    fn json_round_trips() {
        let j = render_json(&result()).unwrap();
        assert_eq!(serde_json::from_str::<LintResult>(&j).unwrap(), result());
    }

    #[test]
    fn exit_codes() {
        let mut r = result();
        assert_eq!(exit_code(&r, None), 1);
        r.diagnostics.remove(0);
        assert_eq!(exit_code(&r, None), 0);
        assert_eq!(exit_code(&r, Some(1)), 0);
        assert_eq!(exit_code(&r, Some(0)), 1);
        assert_eq!(exit_code(&LintResult::default(), Some(0)), 0);
    }
}
