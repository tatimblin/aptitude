//! Which findings are new: subtract the findings of a base lint from the current ones.
//!
//! Used by `aptitude lint --base <ref>` (only new findings are shown by default) and by the
//! `lint --hook` PostToolUse hook (only findings the edit introduced are reported).
//!
//! A current finding is *pre-existing* when the base has a finding of the same rule that is
//! either about the same item (the base item maps to the current item through
//! [`super::diff::match_items`], so editing an item's text keeps its finding) or, failing
//! that, in the same file with the same message once digits are stripped (line numbers and
//! token counts don't matter). Base findings are consumed as they match, so a second copy of
//! an existing finding is new. Findings of the diff rules (which only exist against a base)
//! are always new. Renamed files are mapped with [`renames`] and [`remap`] before matching.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::diff::ItemDiff;
use super::Diagnostic;
use crate::steering::SteeringModel;

/// Rules that report only against a base (`lint --base`): their findings are always new.
pub const DIFF_RULES: &[&str] = &["section-removed", "moved-to-reference", "steps-reordered"];

/// Split `head` into `(shown, hidden)`: findings the base does not have, and the
/// pre-existing ones. `base` are the base lint's findings (paths already mapped through
/// renames); `diff` pairs base items with head items.
pub fn subtract(head: Vec<Diagnostic>, base: &[Diagnostic], diff: &ItemDiff) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
    let base_item_of: HashMap<&str, &str> = diff.matched.iter().map(|(b, h)| (h.id.as_str(), b.id.as_str())).collect();
    let mut used = vec![false; base.len()];
    let mut pre = vec![false; head.len()];
    let mapped = |d: &Diagnostic| d.item_id.as_deref().and_then(|id| base_item_of.get(id).copied());

    // Pass 1: the same item and message; 2: the same item; 3: the same file and message.
    for pass in 0..3 {
        for (hi, h) in head.iter().enumerate() {
            if pre[hi] || DIFF_RULES.contains(&h.rule.as_str()) {
                continue;
            }
            let item = mapped(h);
            let hit = base.iter().enumerate().position(|(bi, b)| {
                !used[bi]
                    && b.rule == h.rule
                    && match pass {
                        0 => item.is_some() && b.item_id.as_deref() == item && strip(&b.message) == strip(&h.message),
                        1 => item.is_some() && b.item_id.as_deref() == item,
                        _ => b.path == h.path && strip(&b.message) == strip(&h.message),
                    }
            });
            if let Some(bi) = hit {
                used[bi] = true;
                pre[hi] = true;
            }
        }
    }
    let (mut shown, mut hidden) = (Vec::new(), Vec::new());
    for (d, p) in head.into_iter().zip(pre) {
        if p { hidden.push(d) } else { shown.push(d) }
    }
    (shown, hidden)
}

/// `message` without ASCII digits.
fn strip(message: &str) -> String {
    message.chars().filter(|c| !c.is_ascii_digit()).collect()
}

/// Files renamed between commit `base` and the working tree, as `(old, new)` paths relative
/// to `root` (`git diff -M --name-status`). Empty when git fails.
pub fn renames(root: &Path, base: &str) -> Vec<(PathBuf, PathBuf)> {
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").arg("-C").arg(root).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let Some(top) = git(&["rev-parse", "--show-toplevel"]) else { return Vec::new() };
    let top = PathBuf::from(top.trim());
    let top = top.canonicalize().unwrap_or(top);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Some(out) = git(&["-C", &top.to_string_lossy(), "diff", "-M", "--name-status", "-z", base]) else {
        return Vec::new();
    };
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    let mut pairs = Vec::new();
    while let Some(status) = fields.next() {
        let n = if status.starts_with('R') || status.starts_with('C') { 2 } else { 1 };
        let paths: Vec<&str> = fields.by_ref().take(n).collect();
        if status.starts_with('R') && paths.len() == 2 {
            let rel = |p: &str| top.join(p).strip_prefix(&root).map(Path::to_path_buf).ok();
            if let (Some(old), Some(new)) = (rel(paths[0]), rel(paths[1])) {
                pairs.push((old, new));
            }
        }
    }
    pairs
}

/// Rewrite a base model's and its findings' paths (and item ids) through `renames`, so they
/// line up with the current tree.
pub fn remap(model: &mut SteeringModel, diags: &mut [Diagnostic], renames: &[(PathBuf, PathBuf)]) {
    if renames.is_empty() {
        return;
    }
    let new_path = |p: &Path| renames.iter().find(|(o, _)| o == p).map(|(_, n)| n.clone());
    let new_id = |id: &str| {
        renames.iter().find_map(|(o, n)| {
            let prefix = format!("{}#", o.to_string_lossy());
            id.strip_prefix(&prefix).map(|rest| format!("{}#{rest}", n.to_string_lossy()))
        })
    };
    for s in &mut model.sources {
        if let Some(n) = new_path(&s.path) {
            s.path = n;
        }
    }
    for i in &mut model.items {
        if let Some(n) = new_path(&i.source) {
            i.source = n;
        }
        if let Some(id) = new_id(&i.id) {
            i.id = id;
        }
    }
    for d in diags {
        if let Some(n) = new_path(&d.path) {
            d.path = n;
        }
        if let Some(id) = d.item_id.as_deref().and_then(new_id) {
            d.item_id = Some(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::diagnostic::{Layer, Severity};
    use crate::lint::diff::match_items;
    use crate::lint::rules::testutil::write;

    fn diag(model: &SteeringModel, path: &str, needle: &str, rule: &str, msg: &str, sev: Severity) -> Diagnostic {
        let item = model.items.iter().find(|i| i.source == Path::new(path) && i.text.contains(needle)).unwrap();
        Diagnostic {
            rule: rule.into(),
            severity: sev,
            layer: Layer::Fact,
            origin: "aptitude:facts".into(),
            path: path.into(),
            line: item.lines.0,
            item_id: Some(item.id.clone()),
            message: msg.into(),
            evidence: vec![],
        }
    }

    fn models(base: &str, head: &str, head_path: &str) -> (SteeringModel, SteeringModel) {
        let b = tempfile::tempdir().unwrap();
        let h = tempfile::tempdir().unwrap();
        write(b.path(), "CLAUDE.md", base);
        write(h.path(), head_path, head);
        (
            crate::steering::build(b.path(), &Default::default()).unwrap(),
            crate::steering::build(h.path(), &Default::default()).unwrap(),
        )
    }

    #[test]
    fn edited_text_keeps_a_finding_pre_existing() {
        let (bm, hm) = models(
            "# T\n\n- run `scripts/old.sh` before you commit any change\n",
            "# T\n\nIntro paragraph added above.\n\n- run `scripts/old.sh` before you commit any change today\n",
            "CLAUDE.md",
        );
        let base = vec![diag(&bm, "CLAUDE.md", "old.sh", "stale-ref", "`scripts/old.sh` does not exist", Severity::Error)];
        // The message changed too (a different wording at a different line): matched by item.
        let head = vec![diag(&hm, "CLAUDE.md", "old.sh", "stale-ref", "`scripts/old.sh` is missing (line 5)", Severity::Error)];
        let (shown, hidden) = subtract(head, &base, &match_items(&bm, &hm));
        assert!(shown.is_empty(), "{shown:?}");
        assert_eq!(hidden.len(), 1);
    }

    #[test]
    fn a_duplicate_counts_as_new_and_diff_rules_are_always_new() {
        let (bm, hm) = models("# T\n\n- alpha beta gamma\n", "# T\n\n- alpha beta gamma\n\n- alpha beta gamma\n", "CLAUDE.md");
        let base = vec![diag(&bm, "CLAUDE.md", "alpha", "x", "same text as line 3", Severity::Warning)];
        let mut second = diag(&hm, "CLAUDE.md", "alpha", "x", "same text as line 5", Severity::Warning);
        second.item_id = hm.items.iter().filter(|i| i.text.contains("alpha")).nth(1).map(|i| i.id.clone());
        let head = vec![diag(&hm, "CLAUDE.md", "alpha", "x", "same text as line 3", Severity::Warning), second];
        let (shown, hidden) = subtract(head, &base, &match_items(&bm, &hm));
        assert_eq!((shown.len(), hidden.len()), (1, 1));

        let mut removed = diag(&hm, "CLAUDE.md", "alpha", "section-removed", "m", Severity::Warning);
        removed.item_id = None;
        let mut b = removed.clone();
        b.path = "CLAUDE.md".into();
        let (shown, _) = subtract(vec![removed], &[b], &match_items(&bm, &hm));
        assert_eq!(shown.len(), 1);
    }

    #[test]
    fn a_rename_keeps_it_pre_existing() {
        let (mut bm, hm) =
            models("# T\n\n- run `scripts/old.sh` first\n", "# T\n\n- run `scripts/old.sh` first\n", "docs/CLAUDE.md");
        let mut base = vec![diag(&bm, "CLAUDE.md", "old.sh", "stale-ref", "gone", Severity::Error)];
        let head = vec![diag(&hm, "docs/CLAUDE.md", "old.sh", "stale-ref", "gone", Severity::Error)];
        // Without the rename the paths differ: new.
        let (shown, _) = subtract(head.clone(), &base, &match_items(&bm, &hm));
        assert_eq!(shown.len(), 1);
        remap(&mut bm, &mut base, &[("CLAUDE.md".into(), "docs/CLAUDE.md".into())]);
        assert_eq!(base[0].path, Path::new("docs/CLAUDE.md"));
        let (shown, hidden) = subtract(head, &base, &match_items(&bm, &hm));
        assert_eq!((shown.len(), hidden.len()), (0, 1));
    }

    #[test]
    fn hidden_errors_do_not_affect_the_exit_code() {
        let (bm, hm) = models("# T\n\n- run `a/b.sh`\n", "# T\n\n- run `a/b.sh`\n\n- note\n", "CLAUDE.md");
        let base = vec![diag(&bm, "CLAUDE.md", "b.sh", "stale-ref", "gone", Severity::Error)];
        let head = vec![
            diag(&hm, "CLAUDE.md", "b.sh", "stale-ref", "gone", Severity::Error),
            diag(&hm, "CLAUDE.md", "note", "budget", "big", Severity::Warning),
        ];
        let (shown, hidden) = subtract(head, &base, &match_items(&bm, &hm));
        let r = crate::lint::LintResult { diagnostics: shown, hidden: hidden.len(), ..Default::default() };
        assert_eq!(crate::lint::output::exit_code(&r, None), 0);
        assert_eq!(crate::lint::output::exit_code(&r, Some(0)), 1);
    }

    #[test]
    fn renames_from_git() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        let sh = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(r).args(args).output().unwrap();
            assert!(ok.status.success(), "{args:?}: {}", String::from_utf8_lossy(&ok.stderr));
        };
        sh(&["init", "-q"]);
        sh(&["config", "user.email", "t@example.invalid"]);
        sh(&["config", "user.name", "t"]);
        write(r, "CLAUDE.md", "some fairly long text so rename detection is sure\nline two\nline three\n");
        sh(&["add", "-A"]);
        sh(&["commit", "-qm", "one"]);
        sh(&["mv", "CLAUDE.md", "AGENTS.md"]);
        assert_eq!(renames(r, "HEAD"), [(PathBuf::from("CLAUDE.md"), PathBuf::from("AGENTS.md"))]);
    }
}
