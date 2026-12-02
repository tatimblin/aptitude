//! `section-removed` (diff): a SKILL.md section was removed while the skill's description,
//! unchanged, still names words only that section backed.

use std::collections::{BTreeMap, BTreeSet};

use super::{read, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::lint::diff::{self, content_words, match_items};
use crate::steering::{ItemKind, SourceKind};

const NAME: &str = "section-removed";

/// With a base: for each SKILL.md whose frontmatter `description` is the same at the base
/// and now, the headings (and items under them) that are gone. Reported when the removed
/// text contained description words (content words, and two-word phrases of them) that the
/// body no longer contains anywhere: the description still promises what the body dropped.
pub struct SectionRemoved;

impl Rule for SectionRemoved {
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
        "A SKILL.md section removed while the unchanged description still names its words"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let Some(base) = ctx.base else { return Vec::new() };
        let d = match_items(base, ctx.model);
        let mut out = Vec::new();
        for src in ctx.model.sources.iter().filter(|s| s.kind == SourceKind::Skill) {
            let path = src.path.as_path();
            let (Some(desc), Some(old_desc)) = (diff::description(ctx.model, path), diff::description(base, path)) else {
                continue;
            };
            if desc != old_desc {
                continue;
            }
            let removed: Vec<_> = d.removed.iter().filter(|i| i.source == path && i.kind != ItemKind::Frontmatter).collect();
            let headings: Vec<_> = removed.iter().filter(|i| i.kind == ItemKind::Heading).collect();
            if headings.is_empty() {
                continue;
            }
            let Some(now) = read(ctx, path) else { continue };
            let body_now = diff::body_of(&now).0.to_lowercase();
            let now_words: BTreeSet<String> = diff::words(&body_now).into_iter().collect();
            let removed_text: String = removed.iter().map(|i| i.text.as_str()).collect::<Vec<_>>().join("\n");
            let removed_words: BTreeSet<String> = diff::words(&removed_text).into_iter().collect();
            let removed_lc = removed_text.to_lowercase();
            let terms = desc_terms(&desc);
            let lost: Vec<&String> = terms
                .iter()
                .filter(|t| {
                    if t.contains(' ') {
                        phrase_in(&removed_lc, t) && !phrase_in(&body_now, t)
                    } else {
                        removed_words.contains(*t) && !now_words.contains(*t)
                    }
                })
                .collect();
            // A phrase whose content words are all reported alone adds nothing.
            let lost: Vec<&String> = lost
                .iter()
                .filter(|t| {
                    !t.contains(' ')
                        || !t
                            .split(' ')
                            .filter(|w| !diff::STOPWORDS.contains(w))
                            .all(|w| lost.iter().any(|l| l.as_str() == w))
                })
                .copied()
                .collect();
            if lost.is_empty() {
                continue;
            }
            let titles: Vec<String> =
                headings.iter().map(|h| format!("`{}`", h.text.trim_start_matches('#').trim())).collect();
            let mut diag = ctx.diag(
                NAME,
                Layer::Fact,
                path,
                diff::description_line(&now),
                format!(
                    "removed {} {} but the unchanged description still names {}",
                    if titles.len() == 1 { "section" } else { "sections" },
                    titles.join(", "),
                    lost.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(", ")
                ),
            );
            diag.evidence.push(format!("the body no longer mentions these; {} lines gone", removed_lines(&removed)));
            diag.item_id = ctx.model.items.iter().find(|i| i.source == path && i.kind == ItemKind::Frontmatter).map(|i| i.id.clone());
            out.push(diag);
        }
        out
    }
}

fn removed_lines(items: &[&&crate::steering::Item]) -> u32 {
    items.iter().map(|i| i.lines.1 + 1 - i.lines.0).sum()
}

/// Description terms: content words of 4+ characters, and adjacent pairs of words that are
/// not both stopwords (`what's for dinner` gives `for dinner`, `what's for`).
fn desc_terms(desc: &str) -> Vec<String> {
    let mut out: BTreeMap<String, ()> = BTreeMap::new();
    for w in content_words(desc) {
        if w.chars().count() >= 4 {
            out.insert(w, ());
        }
    }
    let ws = diff::words(desc);
    for pair in ws.windows(2) {
        let content = pair.iter().filter(|w| !diff::STOPWORDS.contains(&w.as_str())).count();
        if content >= 1 && pair.iter().all(|w| w.chars().count() >= 2) {
            out.insert(pair.join(" "), ());
        }
    }
    out.into_keys().collect()
}

/// `phrase` (space-separated words) occurs in `text` as consecutive words.
fn phrase_in(text: &str, phrase: &str) -> bool {
    let ws = diff::words(text);
    let p: Vec<&str> = phrase.split(' ').collect();
    ws.windows(p.len()).any(|w| w.iter().zip(&p).all(|(a, b)| a == b))
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const FM: &str = "---\nname: chef\ndescription: Plans meals, keeps what's on hand, says what's for dinner.\n---\n# Chef\n\n";

    #[test]
    fn reports_lost_description_words() {
        let base = format!("{FM}## Plan\n\nPlan the week.\n\n### Update what's on hand\n\nKeep the pantry list.\n\n### What's for dinner\n\nRead tonight's plan.\n");
        let head = format!("{FM}## Plan\n\nPlan the week.\n");
        let (_b, _h, bm, hm) = two_trees(&[("skills/chef/SKILL.md", &base)], &[("skills/chef/SKILL.md", &head)]);
        let d = run_base(&SectionRemoved, &bm, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.contains("`Update what's on hand`, `What's for dinner`"), "{}", d[0].message);
        assert!(d[0].message.contains("\"dinner\""), "{}", d[0].message);
        assert!(d[0].message.contains("on hand"), "{}", d[0].message);
        assert_eq!(d[0].line, 3);
        // No base: nothing.
        assert!(run(&SectionRemoved, &hm, "").is_empty());
    }

    #[test]
    fn quiet_when_description_changed_or_words_remain() {
        let base = format!("{FM}## Plan\n\nPlan the week.\n\n### Dinner\n\nwhat's for dinner tonight.\n");
        let head = format!("{FM}## Plan\n\nPlan the week, and what's for dinner.\n");
        let (_b, _h, bm, hm) = two_trees(&[("skills/chef/SKILL.md", &base)], &[("skills/chef/SKILL.md", &head)]);
        assert!(run_base(&SectionRemoved, &bm, &hm, "").is_empty());
        let head2 = head.replace("Plans meals, keeps what's on hand, says", "Plans meals and says").replace(", and what's for dinner", "");
        let (_b, _h, bm, hm) = two_trees(&[("skills/chef/SKILL.md", &base)], &[("skills/chef/SKILL.md", &head2)]);
        assert!(run_base(&SectionRemoved, &bm, &hm, "").is_empty());
    }
}
