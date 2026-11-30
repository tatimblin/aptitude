//! Rendering of a [`LintResult`]: text (grouped by file), JSON, and SARIF 2.1.0; plus the
//! exit-code policy.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{json, Value};

use super::diagnostic::{Diagnostic, Severity};
use super::engine::LintResult;

/// SARIF schema URL emitted in `$schema`.
pub const SARIF_SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";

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
    out
}

/// The [`LintResult`] as pretty JSON.
pub fn render_json(result: &LintResult) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(result)?)
}

/// SARIF 2.1.0 log for `result`.
pub fn sarif(result: &LintResult) -> Value {
    let mut rules: BTreeMap<String, Value> = BTreeMap::new();
    for (name, origin, severity) in &result.rules_run {
        rules.insert(
            name.clone(),
            json!({"id": name, "properties": {"origin": origin, "severity": severity}}),
        );
    }
    for d in &result.diagnostics {
        rules
            .entry(d.rule.clone())
            .or_insert_with(|| json!({"id": d.rule, "properties": {"origin": d.origin}}));
    }
    let results: Vec<Value> = result
        .diagnostics
        .iter()
        .map(|d| {
            let level = match d.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "note",
            };
            let mut physical = json!({
                "artifactLocation": {"uri": d.path.to_string_lossy().replace('\\', "/")},
            });
            if d.line > 0 {
                physical["region"] = json!({"startLine": d.line});
            }
            let mut r = json!({
                "ruleId": d.rule,
                "level": level,
                "message": {"text": d.message},
                "locations": [{"physicalLocation": physical}],
                "properties": {"origin": d.origin, "layer": d.layer},
            });
            if !d.evidence.is_empty() {
                r["properties"]["evidence"] = json!(d.evidence);
            }
            if let Some(id) = &d.item_id {
                r["properties"]["itemId"] = json!(id);
            }
            r
        })
        .collect();
    json!({
        "version": "2.1.0",
        "$schema": SARIF_SCHEMA,
        "runs": [{
            "tool": {"driver": {
                "name": "aptitude",
                "version": env!("CARGO_PKG_VERSION"),
                "informationUri": "https://github.com/tatimblin/aptitude",
                "rules": rules.into_values().collect::<Vec<_>>(),
            }},
            "results": results,
        }],
    })
}

/// [`sarif`] as pretty JSON.
pub fn render_sarif(result: &LintResult) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(&sarif(result))?)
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
            fixes: vec![],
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
    }

    #[test]
    fn sarif_shape() {
        let s: Value = serde_json::from_str(&render_sarif(&result()).unwrap()).unwrap();
        assert_eq!(s["version"], "2.1.0");
        assert!(s["$schema"].as_str().unwrap().contains("sarif"));
        let run = &s["runs"][0];
        assert_eq!(run["tool"]["driver"]["name"], "aptitude");
        assert_eq!(run["tool"]["driver"]["rules"].as_array().unwrap().len(), 3);
        let r = &run["results"][0];
        assert_eq!(r["ruleId"], "stale-ref");
        assert_eq!(r["level"], "error");
        assert_eq!(r["message"]["text"], "stale-ref msg");
        assert_eq!(r["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], "CLAUDE.md");
        assert_eq!(r["locations"][0]["physicalLocation"]["region"]["startLine"], 12);
        assert_eq!(run["results"][2]["level"], "note");
        assert!(run["results"][2]["locations"][0]["physicalLocation"].get("region").is_none());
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
