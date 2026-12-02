//! The findings `profile` leads with: facts from the session logs that point at a steering
//! line, so a user can find steering-caused failures and permission prompts without a test
//! run.
//!
//! - failed calls (denied or errored) by the steering line they were traced to;
//! - permission prompts the user answered with an approval, by line;
//! - the always-loaded sections that cost the most weighted tokens, with the measured
//!   `run --without` effect of their items (or the command that would measure it);
//! - skill files no invocation opened.
//!
//! Counts only. A hit from a session that saw another version of the file lands on a current
//! line only when the diff maps its line there exactly; a line changed or deleted since is
//! named as removed, under its nearest surviving heading; a version with no known text is
//! counted under the file (`(older version of <file>)`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use super::attrib::{Attribution, CallTally, Spot};
use super::measure::{Context, Profile};
use super::pprof::effects;
use crate::steering::{ItemKind, Load, SourceKind};

/// Entries of each list in the default text report.
pub const TOP: usize = 5;

/// Everything `profile` leads with.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Findings {
    /// Sessions read (all origins).
    pub sessions: usize,
    /// Failed calls (denied or errored) in those sessions, traced to a line or not.
    pub failed_calls: u64,
    /// Failed calls by line, most first. Each call is on one row (its primary line), so the
    /// rows sum to `failed_calls` minus `failed_untraced`.
    pub failures: Vec<LineFinding>,
    /// Failed calls traced to no line (no match, or a tie).
    pub failed_untraced: u64,
    /// Calls the user approved at a permission prompt, traced or not.
    pub prompted_calls: u64,
    /// Approved prompts by line, most first (one row per call, as `failures`).
    pub prompts: Vec<LineFinding>,
    /// Approved prompts traced to no line.
    pub prompted_untraced: u64,
    /// Always-loaded sections by weighted tokens, most first.
    pub costly_sections: Vec<SectionCost>,
    /// Skill files no invocation opened.
    pub unopened: Vec<Unopened>,
}

/// Calls that landed on one steering line.
#[derive(Debug, Clone, Serialize)]
pub struct LineFinding {
    /// Repo-relative path.
    pub path: String,
    /// 1-based current line; `None` for a removed line or a version with unknown text.
    pub line: Option<u32>,
    /// For a line changed or deleted since the version the sessions saw: what it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<RemovedLine>,
    /// Calls.
    pub calls: u64,
    /// Of those, from sessions that saw another version of the file (mapped by a line diff).
    pub from_older: u64,
    /// Of those, mapped from a version inferred from git by commit time (`via: git-time`).
    #[serde(skip_serializing_if = "is_zero")]
    pub via_git_time: u64,
    /// Of those, denied.
    pub denied: u64,
    /// Of those, errored.
    pub errored: u64,
    /// Sessions with at least one.
    pub sessions: usize,
    /// Calls by decision (`user_once`, `user_session`, `user_permanent`, `config`, ...).
    pub decided_by: BTreeMap<String, u64>,
    /// The most frequent command or path, as called (first line).
    pub example: Option<String>,
    /// The most frequent reason (first line of the result text), for failed calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Lines the same calls' other parts landed on (a compound command is one call, counted
    /// on this, its first part's line): `:77` → calls.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub also: BTreeMap<String, u64>,
    /// The `needs-approval` lint finding that predicted the calls (only calls exhibiting
    /// its construct): `variable set at :53 (lint: needs-approval)` → calls.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lint: BTreeMap<String, u64>,
}

/// A line of an older version that changed or was deleted since.
#[derive(Debug, Clone, Serialize)]
pub struct RemovedLine {
    /// Its nearest enclosing heading that survives, as it reads now.
    pub heading: Option<String>,
    /// That heading's current line.
    pub heading_line: Option<u32>,
    /// The old line, trimmed.
    pub text: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One section of an always-loaded file.
#[derive(Debug, Clone, Serialize)]
pub struct SectionCost {
    /// Repo-relative path.
    pub path: String,
    /// The section's heading line (`## Architecture`), or `(preamble)`.
    pub heading: String,
    /// 1-based line of the heading (1 for the preamble).
    pub line: u32,
    /// Estimated tokens of the section.
    pub tokens: u32,
    /// Weighted tokens: the file's residency in input-token equivalents, by token share.
    pub weighted: u64,
    /// The largest measured `run --without` effect of an item in the section (points).
    pub effect: Option<i64>,
    /// Items of the section with a measured effect.
    pub tested_items: usize,
    /// `path:line` of the section's largest item: what `run --without` would remove.
    pub largest_item: Option<String>,
}

/// A skill file none of the skill's invocations opened.
#[derive(Debug, Clone, Serialize)]
pub struct Unopened {
    /// Skill name.
    pub skill: String,
    /// Repo-relative path.
    pub path: String,
    /// The skill's invocations.
    pub invocations: usize,
}

fn most(m: &BTreeMap<String, u64>) -> Option<String> {
    // Most frequent; ties: the first in order.
    let max = m.values().max()?;
    m.iter().find(|(_, n)| *n == max).map(|(k, _)| k.clone())
}

fn line_findings(m: &BTreeMap<(String, Spot), CallTally>) -> Vec<LineFinding> {
    let mut v: Vec<LineFinding> = m
        .iter()
        .map(|((path, spot), t)| LineFinding {
            path: path.clone(),
            line: match spot {
                Spot::Line(l) => Some(*l),
                _ => None,
            },
            removed: match spot {
                Spot::Removed { heading, text } => Some(RemovedLine {
                    heading: heading.as_ref().map(|h| h.1.clone()),
                    heading_line: heading.as_ref().map(|h| h.0),
                    text: text.clone(),
                }),
                _ => None,
            },
            calls: t.calls,
            from_older: t.from_older,
            via_git_time: t.via_git_time,
            denied: t.denied,
            errored: t.errored,
            sessions: t.sessions.len(),
            decided_by: t.decided_by.clone(),
            example: most(&t.targets).map(|c| c.lines().next().unwrap_or("").trim().to_string()),
            reason: most(&t.reasons),
            also: t.also.clone(),
            lint: t.lint.clone(),
        })
        .collect();
    v.sort_by(|a, b| b.calls.cmp(&a.calls).then(b.sessions.cmp(&a.sessions)).then(a.path.cmp(&b.path)).then(a.line.cmp(&b.line)));
    v
}

fn heading_level(text: &str) -> usize {
    text.chars().take_while(|c| *c == '#').count()
}

/// One section of a file, as [`sections`] cuts it.
struct Section {
    /// The heading line, or `(preamble)`.
    name: String,
    /// 1-based line of the heading.
    line: u32,
    /// Sum of its items' tokens.
    tokens: u32,
    /// `(line, tokens)` of its largest non-heading item.
    largest: Option<(u32, u32)>,
    /// Last line.
    end: u32,
}

/// The sections of one file, cut at the top heading level, or at the next level when the
/// top level is a single title (`# Project` then `## ...`); text before the first cut is
/// the preamble.
fn sections(items: &[&crate::steering::Item]) -> Vec<Section> {
    let levels: Vec<usize> =
        items.iter().filter(|i| i.kind == ItemKind::Heading).map(|i| heading_level(&i.text)).filter(|l| *l > 0).collect();
    let cut = match levels.iter().min() {
        None => usize::MAX,
        Some(&top) if levels.iter().filter(|l| **l == top).count() == 1 => {
            levels.iter().copied().filter(|l| *l > top).min().unwrap_or(top)
        }
        Some(&top) => top,
    };
    let mut out: Vec<Section> = Vec::new();
    for it in items {
        let first = it.text.lines().next().unwrap_or("").trim().to_string();
        let lvl = if it.kind == ItemKind::Heading { heading_level(&it.text) } else { 0 };
        if lvl > 0 && lvl <= cut && (lvl == cut || out.is_empty()) {
            out.push(Section { name: first, line: it.lines.0, tokens: 0, largest: None, end: it.lines.1 });
        } else if out.is_empty() {
            out.push(Section { name: "(preamble)".into(), line: 1, tokens: 0, largest: None, end: it.lines.1 });
        }
        let s = out.last_mut().expect("pushed above");
        s.tokens += it.tokens;
        s.end = s.end.max(it.lines.1);
        if it.kind != ItemKind::Heading && s.largest.is_none_or(|(_, t)| it.tokens > t) {
            s.largest = Some((it.lines.0, it.tokens));
        }
    }
    out
}

/// Build the findings of `profile` from its attribution.
pub fn build(ctx: &Context, p: &Profile, a: &Attribution) -> Findings {
    let mut f = Findings {
        sessions: p.sessions.total,
        failed_calls: a.failed_calls,
        failures: line_findings(&a.failures),
        prompted_calls: a.prompted_calls,
        prompts: line_findings(&a.prompts),
        ..Default::default()
    };
    let sum = |v: &[LineFinding]| v.iter().map(|x| x.calls).sum::<u64>();
    f.failed_untraced = f.failed_calls.saturating_sub(sum(&f.failures));
    f.prompted_untraced = f.prompted_calls.saturating_sub(sum(&f.prompts));

    let eff = effects(ctx.ledger);
    for src in ctx.model.sources.iter().filter(|s| matches!(s.load, Load::Always) && s.kind != SourceKind::Skill) {
        let key = src.path.to_string_lossy().into_owned();
        let Some(res) = a.residency.get(&key) else { continue };
        if res.weighted == 0 {
            continue;
        }
        let mut items: Vec<_> = ctx.model.items.iter().filter(|i| i.source == src.path).collect();
        items.sort_by_key(|i| i.lines.0);
        let secs = sections(&items);
        let total: u64 = secs.iter().map(|s| u64::from(s.tokens)).sum();
        if total == 0 {
            continue;
        }
        for Section { name: heading, line, tokens, largest, end } in secs {
            let tested: Vec<i64> = eff
                .iter()
                .filter_map(|e| {
                    let it = ctx.model.item(&e.item_id)?;
                    (it.source == src.path && it.lines.0 >= line && it.lines.0 <= end).then_some(e.points)
                })
                .collect();
            f.costly_sections.push(SectionCost {
                path: key.clone(),
                heading,
                line,
                tokens,
                weighted: res.weighted * u64::from(tokens) / total,
                effect: tested.iter().copied().max(),
                tested_items: tested.len(),
                largest_item: largest.map(|(l, _)| format!("{key}:{l}")),
            });
        }
    }
    f.costly_sections.sort_by(|a, b| b.weighted.cmp(&a.weighted).then(a.path.cmp(&b.path)).then(a.line.cmp(&b.line)));
    f.costly_sections.retain(|s| s.weighted > 0);

    for sf in p.skill_files.iter().filter(|sf| sf.invocations > 0) {
        for r in sf.files.iter().filter(|r| r.opened == 0) {
            f.unopened.push(Unopened { skill: sf.skill.clone(), path: r.path.clone(), invocations: sf.invocations });
        }
    }
    f.unopened.sort_by(|a, b| b.invocations.cmp(&a.invocations).then(a.path.cmp(&b.path)));
    f
}

/// `12k`, `1.2M`.
fn human(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{}k", (n + 500) / 1000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// `SKILL_DIR=…` style shortening: one line, at most `max` characters.
fn short(s: &str, max: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        one
    } else {
        format!("{}…", one.chars().take(max - 1).collect::<String>())
    }
}

fn place(f: &LineFinding) -> String {
    match (f.line, &f.removed) {
        (Some(l), _) => format!("{}:{l}", f.path),
        (None, Some(r)) => {
            let what = format!("(line removed since: `{}`)", short(&r.text, 60));
            match &r.heading {
                Some(h) => format!("{} {} {what}", f.path, short(h, 50)),
                None => format!("{} {what}", f.path),
            }
        }
        (None, None) => format!("(older version of {})", f.path),
    }
}

/// The row's note: ` (incl. N from older versions; variable set at old line 76, removed
/// since)`: how many calls were mapped from older versions (for a current line), and the
/// lint finding that predicted them (`N: ` before it when it covers only some calls).
fn older_note(f: &LineFinding) -> String {
    let mut parts = Vec::new();
    if f.line.is_some() && f.from_older > 0 {
        parts.push(format!("incl. {} from older versions", f.from_older));
    }
    for (label, n) in &f.lint {
        parts.push(if *n == f.calls { label.clone() } else { format!("{n}: {label}") });
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join("; "))
    }
}

/// `also :77 (7), :90 (2)`: the lines of the same calls' other parts.
fn also_note(f: &LineFinding) -> Option<String> {
    if f.also.is_empty() {
        return None;
    }
    let mut v: Vec<(&String, &u64)> = f.also.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let shown: Vec<String> =
        v.iter().map(|(k, n)| if **n == f.calls { (*k).clone() } else { format!("{k} ({n})") }).collect();
    Some(format!("also: {} (same calls, counted once on this line)", shown.join(", ")))
}

/// The `+ N more` line of a capped list, with the calls on the lines not shown, and the
/// untraced calls: shown rows + those + untraced = the header's total.
fn tail(o: &mut String, rows: &[LineFinding], shown: usize, untraced: u64, what: &str) {
    if rows.len() > shown {
        let rest: u64 = rows[shown..].iter().map(|x| x.calls).sum();
        o.push_str(&format!(
            "    + {} more lines with {} (--files or --json lists all)\n",
            rows.len() - shown,
            plural(rest, what, &format!("{what}s"))
        ));
    }
    if untraced > 0 {
        o.push_str(&format!("    + {} traced to no line (no match, or a tie)\n", plural(untraced, what, &format!("{what}s"))));
    }
}

/// The width of the place column: the longest place up to 60 characters (a longer one, a
/// removed line, overflows rather than pushing every row right).
fn place_width<'a>(places: impl Iterator<Item = &'a str>) -> usize {
    places.map(|p| p.chars().count()).filter(|n| *n <= 60).max().unwrap_or(0)
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn approvals(by: &BTreeMap<String, u64>) -> String {
    let word = |k: &str| match k {
        "user_once" => "approved once",
        "user_session" => "approved for the session",
        "user_permanent" => "approved and saved as a rule",
        _ => "other",
    };
    let mut v: Vec<(&String, &u64)> = by.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    if v.len() == 1 {
        return word(v[0].0).to_string();
    }
    v.iter().map(|(k, n)| format!("{n} {}", word(k))).collect::<Vec<_>>().join(", ")
}

/// The findings as text, each list capped at `cap` entries (`None`: all).
pub fn text(f: &Findings, p: &Profile, cap: Option<usize>) -> String {
    let take = |n: usize| cap.map_or(n, |c| n.min(c));
    let more = |o: &mut String, n: usize| {
        if let Some(c) = cap.filter(|c| n > *c) {
            o.push_str(&format!("    + {} more (--files or --json lists all)\n", n - c));
        }
    };
    let s = &p.sessions;
    let mut o = format!("findings ({} sessions: {} yours, {} runs", s.total, s.user, s.runs);
    if s.installed > 0 {
        o.push_str(&format!(", {} in other projects", s.installed));
    }
    o.push_str(")\n");

    if f.failures.is_empty() {
        o.push_str(&format!("  failed calls by steering line: none traced ({} failed calls in all)\n", f.failed_calls));
    } else {
        o.push_str(&format!(
            "  failed calls by steering line ({} failed calls in all; each on one line, a compound command on its first part's):\n",
            f.failed_calls
        ));
        let mut rows = Vec::new();
        for x in &f.failures[..take(f.failures.len())] {
            let mut what = Vec::new();
            if x.denied > 0 {
                what.push(format!("{} denied", x.denied));
            }
            if x.errored > 0 {
                what.push(format!("{} errored", x.errored));
            }
            rows.push((
                place(x),
                format!("{} in {}/{} sessions{}", what.join(", "), x.sessions, f.sessions, older_note(x)),
                x.example.as_deref().map(|e| format!("`{}`", short(e, 60))).unwrap_or_default(),
                x.reason.clone(),
                also_note(x),
            ));
        }
        let w0 = place_width(rows.iter().map(|r| r.0.as_str()));
        let w1 = rows.iter().map(|r| r.1.chars().count()).max().unwrap_or(0);
        for (a, b, c, r, also) in rows {
            o.push_str(format!("    {a:<w0$}  {b:<w1$}  {c}").trim_end());
            o.push('\n');
            if let Some(also) = also {
                o.push_str(&format!("        {also}\n"));
            }
            if let Some(r) = r {
                o.push_str(&format!("        [{}]\n", short(&r, 100)));
            }
        }
        tail(&mut o, &f.failures, take(f.failures.len()), f.failed_untraced, "call");
    }

    if f.prompts.is_empty() {
        o.push_str(&format!(
            "  permission prompts you answered, by steering line: none traced ({} approved in all)\n",
            f.prompted_calls
        ));
    } else {
        o.push_str(&format!(
            "  permission prompts you answered, by steering line ({} approved in all):\n",
            f.prompted_calls
        ));
        let rows: Vec<(String, String, String, Option<String>)> = f.prompts[..take(f.prompts.len())]
            .iter()
            .map(|x| {
                (
                    place(x),
                    format!(
                        "{} ({}) in {}/{} sessions{}",
                        plural(x.calls, "prompt", "prompts"),
                        approvals(&x.decided_by),
                        x.sessions,
                        f.sessions,
                        older_note(x)
                    ),
                    x.example.as_deref().map(|e| format!("`{}`", short(e, 60))).unwrap_or_default(),
                    also_note(x),
                )
            })
            .collect();
        let w0 = place_width(rows.iter().map(|r| r.0.as_str()));
        let w1 = rows.iter().map(|r| r.1.chars().count()).max().unwrap_or(0);
        for (a, b, c, also) in rows {
            o.push_str(format!("    {a:<w0$}  {b:<w1$}  {c}").trim_end());
            o.push('\n');
            if let Some(also) = also {
                o.push_str(&format!("        {also}\n"));
            }
        }
        tail(&mut o, &f.prompts, take(f.prompts.len()), f.prompted_untraced, "prompt");
    }

    if !f.costly_sections.is_empty() {
        o.push_str("  costliest always-loaded sections (weighted tokens):\n");
        let rows: Vec<(String, String, String)> = f.costly_sections[..take(f.costly_sections.len())]
            .iter()
            .map(|x| {
                let effect = match (x.effect, &x.largest_item) {
                    (Some(e), _) => format!(
                        "(effect: {e} points, largest of {} tested {})",
                        x.tested_items,
                        if x.tested_items == 1 { "item" } else { "items" }
                    ),
                    (None, Some(it)) => format!("(effect: untested → aptitude run --without {it})"),
                    (None, None) => "(effect: untested)".to_string(),
                };
                (format!("{} {}", x.path, short(&x.heading, 50)), human(x.weighted), effect)
            })
            .collect();
        let w0 = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
        let w1 = rows.iter().map(|r| r.1.chars().count()).max().unwrap_or(0);
        for (a, b, c) in rows {
            o.push_str(&format!("    {a:<w0$}  {b:>w1$}  {c}\n"));
        }
        more(&mut o, f.costly_sections.len());
    }

    if !f.unopened.is_empty() {
        let shown: Vec<String> = f.unopened[..take(f.unopened.len())]
            .iter()
            .map(|u| format!("{} (0/{} invocations)", u.path, u.invocations))
            .collect();
        o.push_str(&format!("  skill files never opened: {}", shown.join(", ")));
        match cap.filter(|c| f.unopened.len() > *c) {
            Some(c) => o.push_str(&format!(", + {} more\n", f.unopened.len() - c)),
            None => o.push('\n'),
        }
    }
    o
}

/// The `go tool pprof` command that opens what the findings point at: the top failed or
/// prompted line's file, per line; else the per-line view of every SKILL.md.
pub fn pprof_hint(f: &Findings, out: &Path) -> String {
    let o = out.display();
    // Only findings on a current line: pprof's lines are the working tree's.
    let current = |v: &[LineFinding]| v.iter().find(|x| x.line.is_some()).cloned();
    let (index, path) = match (current(&f.failures), current(&f.prompts)) {
        (Some(x), _) => (if x.denied > 0 { "denials" } else { "errors" }, Some(x.path)),
        (None, Some(x)) => ("prompts", Some(x.path)),
        _ => ("actions", None),
    };
    let show = match path {
        Some(p) => format!("{}$", regex::escape(&p)),
        None => "SKILL\\.md$".to_string(),
    };
    format!("go tool pprof -list . -sample_index={index} -show='{show}' {o}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::attrib::CallTally;

    #[test]
    fn older_versions_rank_with_lines_but_name_no_line() {
        let mut m: BTreeMap<(String, Spot), CallTally> = BTreeMap::new();
        let tally = |calls: u64| CallTally { calls, denied: calls, ..Default::default() };
        m.insert(("a.md".into(), Spot::Line(3)), tally(1));
        m.insert(("a.md".into(), Spot::Older), tally(5));
        m.insert(("b.md".into(), Spot::Line(9)), CallTally { from_older: 2, ..tally(3) });
        let removed = Spot::Removed { heading: Some((7, "## Paths".into())), text: "SKILL_DIR=/abs/path".into() };
        m.insert(("c.md".into(), removed), tally(4));
        m.insert(("c.md".into(), Spot::Removed { heading: None, text: "gone".into() }), tally(2));
        let v = line_findings(&m);
        let places: Vec<String> = v.iter().map(place).collect();
        assert_eq!(
            places,
            [
                "(older version of a.md)",
                "c.md ## Paths (line removed since: `SKILL_DIR=/abs/path`)",
                "b.md:9",
                "c.md (line removed since: `gone`)",
                "a.md:3"
            ]
        );
        assert_eq!(older_note(&v[2]), " (incl. 2 from older versions)");
        assert_eq!(older_note(&v[1]), "", "a removed line is from an older version by definition");
        assert_eq!(older_note(&v[4]), "");
    }

    #[test]
    fn a_row_counts_each_call_once_and_the_tail_adds_up_to_the_total() {
        let mut m: BTreeMap<(String, Spot), CallTally> = BTreeMap::new();
        let removed = Spot::Removed { heading: Some((7, "## Check".into())), text: "claude plugin details foo".into() };
        let mut t = CallTally { calls: 7, denied: 7, ..Default::default() };
        t.also.insert("old line 77, removed since".into(), 6);
        t.lint.insert("variable set at old line 53, removed since".into(), 5);
        m.insert(("s.md".into(), removed), t);
        let mut t = CallTally { calls: 5, denied: 5, from_older: 5, ..Default::default() };
        t.lint.insert("variable set at old line 76, removed since".into(), 5);
        m.insert(("r.md".into(), Spot::Line(119)), t);
        m.insert(("s.md".into(), Spot::Line(53)), CallTally { calls: 2, denied: 2, ..Default::default() });
        let v = line_findings(&m);
        assert_eq!(older_note(&v[1]), " (incl. 5 from older versions; variable set at old line 76, removed since)");
        assert_eq!(older_note(&v[0]), " (5: variable set at old line 53, removed since)", "5 of its 7 calls");
        assert_eq!(also_note(&v[0]).unwrap(), "also: old line 77, removed since (6) (same calls, counted once on this line)");
        // Capped at two rows with 4 untraced: 7 + 5 shown, 2 on the hidden row, 4 untraced = 18.
        let mut o = String::new();
        tail(&mut o, &v, 2, 4, "call");
        assert_eq!(o, "    + 1 more lines with 2 calls (--files or --json lists all)\n    + 4 calls traced to no line (no match, or a tie)\n");
        let shown: u64 = v[..2].iter().map(|x| x.calls).sum();
        assert_eq!(shown + 2 + 4, 18);
    }

    #[test]
    fn helpers() {
        assert_eq!(human(9_999), "9999");
        assert_eq!(human(254_400), "254k");
        assert_eq!(human(1_250_000), "1.2M");
        assert_eq!(short("a  b\nc", 10), "a b c");
        assert_eq!(short("abcdefghijkl", 5), "abcd…");
        let by = |v: &[(&str, u64)]| v.iter().map(|(k, n)| (k.to_string(), *n)).collect::<BTreeMap<_, _>>();
        assert_eq!(approvals(&by(&[("user_once", 4)])), "approved once");
        assert_eq!(approvals(&by(&[("user_once", 1), ("user_session", 3)])), "3 approved for the session, 1 approved once");
    }
}
