//! Whether a call's denial was predicted by a `needs-approval` lint finding: only when the
//! call itself exhibits the construct (it sets a variable it uses, two `cd`s, ...), so a call
//! written without the construct never inherits a finding of its line.

use crate::steering::shell::{self, Ask, AskKind};

/// The constructs a call exhibits that make Claude Code always ask: [`shell::always_asks`]
/// of the command, plus any kind whose reason text or code (`assigned-variable`) appears in
/// `reason` (the denial message, the reason code).
pub fn exhibited(cmd: &str, reason: &str) -> Vec<Ask> {
    let mut out = shell::always_asks(cmd);
    for kind in [
        AskKind::AssignedVariable,
        AskKind::MultiCd,
        AskKind::CdCompoundWrite,
        AskKind::CdCompoundRedirect,
        AskKind::ProcessSubstitution,
    ] {
        if !out.iter().any(|a| a.kind == kind) && (reason.contains(kind.reason()) || reason.contains(kind.code())) {
            out.push(Ask { kind, subject: String::new(), used_on: Vec::new() });
        }
    }
    out
}

/// The `needs-approval` finding of a doc (`doc_asks`, as [`shell::doc_asks`] gives them)
/// that predicted a call's denial: one of the call's `exhibited` constructs, of the same
/// kind, on one of the call's `lines` in that doc, or (a variable) set on another line and
/// used on one of them, or set under the same name the call sets. As `(line, ask)`: the line
/// the finding is on (for a variable, where it is set). None when the call shows no such
/// construct: a call written without it never inherits its line's finding.
pub fn predicted_ask<'a>(exhibited: &[Ask], doc_asks: &'a [(usize, Ask)], lines: &[u32]) -> Option<&'a (usize, Ask)> {
    let on_line = |(l, a): &(usize, Ask)| lines.contains(&(*l as u32)) || a.used_on.iter().any(|u| lines.contains(&(*u as u32)));
    let same_var = |(_, a): &(usize, Ask)| {
        a.kind == AskKind::AssignedVariable && exhibited.iter().any(|e| e.kind == a.kind && !e.subject.is_empty() && e.subject == a.subject)
    };
    let kinds: Vec<AskKind> = exhibited.iter().map(|e| e.kind).collect();
    let cands = doc_asks.iter().filter(|x| kinds.contains(&x.1.kind));
    // A finding tied to the call's lines first, then a variable of the same name.
    let cands: Vec<&(usize, Ask)> = cands.collect();
    cands.iter().copied().find(|x| on_line(x)).or_else(|| cands.iter().copied().find(|x| same_var(x)))
}

