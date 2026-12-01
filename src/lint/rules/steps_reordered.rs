//! `steps-reordered` (diff): the order of sections and steps, compared with the base.

use std::collections::BTreeMap;
use std::path::Path;

use super::FACTS;
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::lint::diff::{self, match_items};
use crate::steering::{Item, ItemKind};

const NAME: &str = "steps-reordered";

/// With a base: sibling headings (same parent section and level) and numbered list items
/// (same section) whose relative order changed. Items are matched as in [`diff::match_items`],
/// so a step renumbered along with the move is still the same step. The steps outside the
/// longest run that kept its order are reported, at their new line.
pub struct StepsReordered;

impl Rule for StepsReordered {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "Numbered steps or sibling sections whose relative order changed since the base"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let Some(base) = ctx.base else { return Vec::new() };
        let d = match_items(base, ctx.model);
        // Group key: (source, kind, parent section, heading level) -> base-ordered pairs.
        type Key<'a> = (&'a Path, bool, Vec<String>, usize);
        let mut groups: BTreeMap<Key, Vec<(&Item, &Item)>> = BTreeMap::new();
        for (b, h) in &d.matched {
            let key = match b.kind {
                ItemKind::Heading => (b.source.as_path(), true, diff::norm_section(&b.section), level(&b.text)),
                ItemKind::Bullet if diff::step_number(&b.text).is_some() && diff::step_number(&h.text).is_some() => {
                    (b.source.as_path(), false, diff::norm_section(&b.section), 0)
                }
                _ => continue,
            };
            if !super::is_md_path(&b.source) {
                continue;
            }
            groups.entry(key).or_default().push((b, h));
        }
        let mut out = Vec::new();
        for ((path, heading, _, _), mut pairs) in groups {
            if pairs.len() < 2 {
                continue;
            }
            pairs.sort_by_key(|(b, _)| b.lines.0);
            let head_pos: Vec<u32> = pairs.iter().map(|(_, h)| h.lines.0).collect();
            let keep = lis(&head_pos);
            let mut now: Vec<&(&Item, &Item)> = pairs.iter().collect();
            now.sort_by_key(|(_, h)| h.lines.0);
            for (i, (_, h)) in pairs.iter().enumerate() {
                if keep.contains(&i) {
                    continue;
                }
                let new_idx = now.iter().position(|(_, x)| x.id == h.id).unwrap_or(0);
                let what = if heading { "section" } else { "step" };
                let after = if new_idx > 0 { format!(", now after `{}`", title(now[new_idx - 1].1)) } else { ", now first".into() };
                let mut diag = ctx.diag(
                    NAME,
                    Layer::Fact,
                    path,
                    h.lines.0,
                    format!(
                        "{what} `{}` moved from position {} to {} of {}{after}",
                        title(h),
                        i + 1,
                        new_idx + 1,
                        pairs.len()
                    ),
                );
                diag.item_id = Some(h.id.clone());
                diag.evidence.push(format!(
                    "base order: {}",
                    pairs.iter().map(|(b, _)| format!("`{}`", title(b))).collect::<Vec<_>>().join(" → ")
                ));
                out.push(diag);
            }
        }
        out
    }
}

fn level(text: &str) -> usize {
    text.chars().take_while(|c| *c == '#').count()
}

/// A heading's title or a list item's first line, without markers.
fn title(i: &Item) -> String {
    let first = i.text.lines().next().unwrap_or("").trim().trim_start_matches('#').trim();
    let t = diff::strip_number(first).trim_end_matches(':');
    t.chars().take(60).collect()
}

/// Indices of a longest strictly increasing subsequence of `v`.
fn lis(v: &[u32]) -> Vec<usize> {
    let n = v.len();
    let mut len = vec![1usize; n];
    let mut prev = vec![usize::MAX; n];
    for i in 0..n {
        for j in 0..i {
            if v[j] < v[i] && len[j] + 1 > len[i] {
                len[i] = len[j] + 1;
                prev[i] = j;
            }
        }
    }
    let Some(mut at) = (0..n).max_by_key(|&i| (len[i], std::cmp::Reverse(i))) else { return Vec::new() };
    let mut out = vec![at];
    while prev[at] != usize::MAX {
        at = prev[at];
        out.push(at);
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const FM: &str = "---\nname: lr\ndescription: d\n---\n# LR\n\n## Workflow\n\n";

    #[test]
    fn swapped_headings_and_list_steps() {
        let base = format!("{FM}### 1. Confirm the hook\n\nCheck it.\n\n### 2. Decide\n\nPick one.\n\n### 3. Register it\n\nRun add.\n\n### 4. Inspect\n\nList.\n");
        let head = format!("{FM}### 1. Decide\n\nPick one.\n\n### 2. Register it\n\nRun add.\n\n### 3. Confirm the hook\n\nCheck it.\n\n### 4. Inspect\n\nList.\n");
        let (_b, _h, bm, hm) = two_trees(&[("skills/lr/SKILL.md", &base)], &[("skills/lr/SKILL.md", &head)]);
        let d = run_base(&StepsReordered, &bm, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].message, "section `Confirm the hook` moved from position 1 to 3 of 4, now after `Register it`");
        assert_eq!(d[0].line, 17);
        // Same order: nothing.
        let (_b, _h, bm, hm) = two_trees(&[("skills/lr/SKILL.md", &base)], &[("skills/lr/SKILL.md", &base)]);
        assert!(run_base(&StepsReordered, &bm, &hm, "").is_empty());

        let lb = format!("{FM}1. Fetch the calendar data first.\n2. Write the plan file now.\n3. Commit the plan file.\n");
        let lh = format!("{FM}1. Write the plan file now.\n2. Fetch the calendar data first.\n3. Commit the plan file.\n");
        let (_b, _h, bm, hm) = two_trees(&[("CLAUDE.md", &lb)], &[("CLAUDE.md", &lh)]);
        let d = run_base(&StepsReordered, &bm, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.starts_with("step `"), "{}", d[0].message);
    }

    #[test]
    fn lis_indices() {
        assert_eq!(lis(&[3, 1, 2, 4]), [1, 2, 3]);
    }
}
