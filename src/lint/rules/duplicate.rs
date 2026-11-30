//! `duplicate`: the same rule written twice where both copies load together.

use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;

use super::{is_md, params, word_count, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use crate::steering::{Item, ItemKind, Load};

const NAME: &str = "duplicate";

/// Bullets and paragraphs of `.md` sources whose word 3-shingle Jaccard similarity is at least
/// `similarity`. Items are only compared within a group that loads together: all
/// always-loaded sources, or the files of one skill. The later copy (by path, then line) is
/// reported, with a fix removing it.
///
/// Items with fewer than `min(3, min_words)` words outside inline code are skipped: a list
/// entry that is just a path or identifier (a file checklist, a step that names an API) repeats
/// by structure, not as a duplicated rule.
pub struct Duplicate;

/// Parameters of [`Duplicate`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DuplicateParams {
    /// Minimum Jaccard similarity of word 3-shingles (0..=1). Default 0.85.
    pub similarity: f64,
    /// Items with fewer words are ignored. Default 6.
    pub min_words: usize,
}

impl Default for DuplicateParams {
    fn default() -> Self {
        Self {
            similarity: 0.85,
            min_words: 6,
        }
    }
}

impl Rule for Duplicate {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Threshold
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "The same rule written twice in steering that loads together"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: DuplicateParams = match params(ctx, NAME, Layer::Threshold) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let model = ctx.model;

        // Group key: None = always loaded; Some(skill) = that skill's files.
        let mut groups: BTreeMap<Option<&str>, Vec<&Item>> = BTreeMap::new();
        for item in &model.items {
            if !matches!(item.kind, ItemKind::Bullet | ItemKind::Paragraph) {
                continue;
            }
            let Some(src) = model.source(&item.source) else {
                continue;
            };
            if !is_md(src) {
                continue;
            }
            let key = if let Some(skill) = src.skill.as_deref() {
                Some(skill)
            } else if src.load == Load::Always {
                None
            } else {
                continue;
            };
            groups.entry(key).or_default().push(item);
        }

        let mut out = Vec::new();
        for mut items in groups.into_values() {
            items.sort_by(|a, b| (&a.source, a.lines.0).cmp(&(&b.source, b.lines.0)));
            let shingles: Vec<Option<HashSet<String>>> = items
                .iter()
                .map(|i| {
                    if word_count(&strip_code_spans(&i.text)) < p.min_words.min(3) {
                        return None;
                    }
                    shingles(&i.text, p.min_words)
                })
                .collect();
            for j in 1..items.len() {
                let Some(sj) = &shingles[j] else { continue };
                let best = (0..j)
                    .filter_map(|i| shingles[i].as_ref().map(|si| (i, jaccard(si, sj))))
                    .filter(|(_, s)| *s >= p.similarity)
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((i, sim)) = best {
                    let (a, b) = (items[i], items[j]);
                    let mut d = ctx.diag(
                        NAME,
                        Layer::Threshold,
                        &b.source,
                        b.lines.0,
                        format!(
                            "same as {}:{} (similarity {:.2})",
                            a.source.display(),
                            a.lines.0,
                            sim
                        ),
                    );
                    d.item_id = Some(b.id.clone());
                    d.fixes.push(Edit::Remove { item: b.id.clone() });
                    out.push(d);
                }
            }
        }
        out.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
        out
    }
}

/// `text` with inline code spans (`` `...` ``) removed.
fn strip_code_spans(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_code = false;
    for c in text.chars() {
        if c == '`' {
            in_code = !in_code;
            out.push(' ');
        } else if !in_code {
            out.push(c);
        }
    }
    out
}

/// Word 3-shingles of lowercased alphanumeric tokens; `None` below `min_words` words.
fn shingles(text: &str, min_words: usize) -> Option<HashSet<String>> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    if words.len() < min_words.max(1) {
        return None;
    }
    if words.len() < 3 {
        return Some(HashSet::from([words.join(" ")]));
    }
    Some(words.windows(3).map(|w| w.join(" ")).collect())
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::SourceKind;

    const RULE: &str = "- Always run the full test suite before you open a pull request";

    #[test]
    fn same_text_twice_in_root_claude_md() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 4, RULE)
            .item(
                ItemKind::Bullet,
                9,
                "- Use pnpm for every package operation in this repo",
            )
            .item(ItemKind::Bullet, 30, RULE)
            .build();
        let d = run(&Duplicate, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, 30);
        assert_eq!(d[0].message, "same as CLAUDE.md:4 (similarity 1.00)");
        assert_eq!(
            d[0].fixes,
            vec![Edit::Remove {
                item: d[0].item_id.clone().unwrap()
            }]
        );
    }

    #[test]
    fn across_always_loaded_sources() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 4, RULE)
            .source(".claude/rules/testing.md", SourceKind::ClaudeRules)
            .item(
                ItemKind::Paragraph,
                2,
                "Always run the full test suite before you open a pull request.",
            )
            .build();
        let d = run(&Duplicate, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(
            d[0].path,
            std::path::Path::new("CLAUDE.md"),
            "later by path"
        );
    }

    #[test]
    fn vendored_boilerplate_in_two_skills_is_not_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .skill("skills/a")
            .item(ItemKind::Paragraph, 5, RULE)
            .skill("skills/b")
            .item(ItemKind::Paragraph, 5, RULE)
            .build();
        assert!(run(&Duplicate, &m, "").is_empty());
    }

    #[test]
    fn within_one_skill_and_not_on_demand_vs_always() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .skill("skills/a")
            .item(ItemKind::Paragraph, 5, RULE)
            .skill_file("skills/a", "references/x.md")
            .item(ItemKind::Bullet, 2, RULE)
            .source("db/CLAUDE.md", SourceKind::ClaudeMd)
            .load(Load::OnRead { dir: "db".into() })
            .item(ItemKind::Bullet, 2, RULE)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 2, RULE)
            .build();
        let d = run(&Duplicate, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].path, std::path::Path::new("skills/a/references/x.md"));
    }

    #[test]
    fn short_items_code_and_dissimilar_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 1, "- Use pnpm")
            .item(ItemKind::Bullet, 2, "- Use pnpm")
            .item(
                ItemKind::Code,
                3,
                "```\nnpm run build && npm run test && npm run lint\n```",
            )
            .item(
                ItemKind::Code,
                6,
                "```\nnpm run build && npm run test && npm run lint\n```",
            )
            .item(
                ItemKind::Bullet,
                9,
                "- Always run the unit tests before you push a branch",
            )
            .build();
        assert!(run(&Duplicate, &m, "").is_empty());
        assert!(run(&Duplicate, &m, "min_words: 1").len() == 1);
    }

    #[test]
    fn path_only_list_entries_are_not_duplicates() {
        // The same file listed in two checklists, or the same API step in two workflows.
        let dir = tempfile::tempdir().unwrap();
        let entry = "- [ ] `crate-a/src/services/{name}/state.rs` (add module)";
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 3, entry)
            .item(ItemKind::Bullet, 9, entry)
            .item(
                ItemKind::Bullet,
                12,
                "- Use `assets/general-template.md` for:",
            )
            .item(
                ItemKind::Bullet,
                20,
                "- Use `assets/general-template.md` for:",
            )
            .item(
                ItemKind::Bullet,
                30,
                "- Run `cargo test --all-features` before committing",
            )
            .item(
                ItemKind::Bullet,
                40,
                "- Run `cargo test --all-features` before committing",
            )
            .build();
        let d = run(&Duplicate, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].line, 40);
    }

    #[test]
    fn similarity_threshold() {
        let a: HashSet<_> = shingles("a b c d e f", 1).unwrap();
        let b: HashSet<_> = shingles("a b c d e g", 1).unwrap();
        assert!((jaccard(&a, &b) - 0.6).abs() < 1e-9);
    }
}
