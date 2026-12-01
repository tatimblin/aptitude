//! `steps-reordered` and `rule-buried` (diff): where sections and steps sit, compared with
//! the base.

use std::collections::BTreeMap;
use std::path::Path;

use super::{params, FACTS, NO_PRESET};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::lint::diff::{self, match_items};
use crate::steering::{Item, ItemKind, SteeringModel};

const NAME: &str = "steps-reordered";
const BURIED: &str = "rule-buried";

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

/// `rule-buried`: with a base, a heading whose position in its file moved deeper by at least
/// `min_shift` of the file (default 0.30): "`Ground rules` moved from 9% to 59% of the body".
/// A measurement, off by default; positions are offsets into the text after the frontmatter.
pub struct RuleBuried;

#[derive(Debug, serde::Deserialize)]
#[serde(default)]
struct BuriedParams {
    min_shift: f64,
}

impl Default for BuriedParams {
    fn default() -> Self {
        Self { min_shift: 0.30 }
    }
}

impl Rule for RuleBuried {
    fn name(&self) -> &'static str {
        BURIED
    }
    fn layer(&self) -> Layer {
        Layer::Threshold
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        NO_PRESET
    }
    fn description(&self) -> &'static str {
        "A section that moved deeper into its file by at least `min_shift` of the file"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let Some(base) = ctx.base else { return Vec::new() };
        let p: BuriedParams = match params(ctx, BURIED, Layer::Threshold) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let d = match_items(base, ctx.model);
        let mut texts: BTreeMap<(&Path, bool), Option<String>> = BTreeMap::new();
        let mut buried: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for (b, h) in d.matched.iter().filter(|(b, _)| b.kind == ItemKind::Heading && super::is_md_path(&b.source)) {
            let old = texts.entry((b.source.as_path(), false)).or_insert_with(|| read_at(base, &b.source)).clone();
            let new = texts.entry((h.source.as_path(), true)).or_insert_with(|| read_at(ctx.model, &h.source)).clone();
            let (Some(old), Some(new)) = (old, new) else { continue };
            let (Some((bp, bt)), Some((hp, ht))) = (position(&old, b.lines.0), position(&new, h.lines.0)) else { continue };
            if hp - bp < p.min_shift {
                continue;
            }
            // A subsection moves with its parent: report the parent only.
            if h.section.last().is_some_and(|parent| buried.iter().any(|t| t == &diff::strip_number(parent).to_lowercase())) {
                continue;
            }
            buried.push(diff::norm_title(&h.text));
            let mut diag = ctx.diag(
                BURIED,
                Layer::Threshold,
                &h.source,
                h.lines.0,
                format!(
                    "`{}` moved from {:.0}% to {:.0}% of the file (~{} → ~{} tokens in)",
                    title(h),
                    bp * 100.0,
                    hp * 100.0,
                    bt,
                    ht
                ),
            );
            diag.item_id = Some(h.id.clone());
            out.push(diag);
        }
        out
    }
}

fn read_at(model: &SteeringModel, rel: &Path) -> Option<String> {
    std::fs::read_to_string(model.root.join(rel)).ok()
}

/// `(fraction of the body before line, approx tokens before it)` for 1-based `line`.
fn position(text: &str, line: u32) -> Option<(f64, usize)> {
    let (body, start) = diff::body_of(text);
    if body.is_empty() {
        return None;
    }
    let off: usize = text.split_inclusive('\n').take(line.saturating_sub(1) as usize).map(str::len).sum();
    let at = off.saturating_sub(start);
    Some((at as f64 / body.len() as f64, at / 4))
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
    fn buried_rule() {
        let filler: String = (0..40).map(|i| format!("- example line {i} with some words\n")).collect();
        let base = format!("{FM}## Ground rules\n\n- Never order.\n\n## Example\n\n{filler}");
        let head = format!("{FM}## Example\n\n{filler}\n## Ground rules\n\n- Never order.\n");
        let (_b, _h, bm, hm) = two_trees(&[("skills/lr/SKILL.md", &base)], &[("skills/lr/SKILL.md", &head)]);
        let d = run_base(&RuleBuried, &bm, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.starts_with("`Ground rules` moved from "), "{}", d[0].message);
        assert!(run_base(&RuleBuried, &bm, &hm, "min_shift: 0.99").is_empty());
        assert_eq!(lis(&[3, 1, 2, 4]), [1, 2, 3]);
    }
}
