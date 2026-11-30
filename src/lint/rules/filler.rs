//! `filler`: stock phrases that cost tokens without steering anything.

use serde::Deserialize;

use super::{line_at, params, word_count, SUGGESTED};
use crate::lint::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use crate::steering::{ItemKind, SourceKind};

const NAME: &str = "filler";

/// Items containing one of `phrases` (case-insensitive). Offers removal only for short items
/// (≤ 12 words), where the phrase is most of the item. One finding per item. Headings, code
/// and frontmatter are not checked.
pub struct Filler;

/// Parameters of [`Filler`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FillerParams {
    /// Phrases to flag.
    pub phrases: Vec<String>,
}

impl Default for FillerParams {
    fn default() -> Self {
        Self {
            phrases: [
                "This file provides guidance",
                "best practices",
                "clean code",
                "make sure to",
                "it is important to",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

impl Rule for Filler {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Opinion
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        SUGGESTED
    }
    fn description(&self) -> &'static str {
        "Stock phrases that cost tokens without steering anything"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: FillerParams = match params(ctx, NAME, Layer::Opinion) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let phrases: Vec<(String, String)> = p
            .phrases
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| (s.to_lowercase(), s))
            .collect();
        let mut out = Vec::new();
        for item in &ctx.model.items {
            // A heading ("## Testing Best Practices") names a section; it steers nothing either
            // way and costs a few tokens.
            if matches!(
                item.kind,
                ItemKind::Code | ItemKind::Frontmatter | ItemKind::Heading
            ) {
                continue;
            }
            if ctx
                .model
                .source(&item.source)
                .is_some_and(|s| s.kind == SourceKind::Settings)
            {
                continue;
            }
            let lower = item.text.to_lowercase();
            let Some((at, phrase)) = phrases
                .iter()
                .find_map(|(l, p)| lower.find(l.as_str()).map(|at| (at, p)))
            else {
                continue;
            };
            // `to_lowercase` can change byte lengths; only trust `at` when it did not.
            let at = if lower.len() == item.text.len() {
                at
            } else {
                0
            };
            let mut d = ctx.diag(
                NAME,
                Layer::Opinion,
                &item.source,
                line_at(item, at),
                format!("filler phrase \"{phrase}\""),
            );
            d.item_id = Some(item.id.clone());
            if word_count(&item.text) <= 12 {
                d.fixes.push(Edit::Remove {
                    item: item.id.clone(),
                });
            }
            out.push(d);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    #[test]
    fn flags_phrases_and_offers_removal_for_short_items() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(
                ItemKind::Paragraph,
                3,
                "This file provides guidance to Claude Code when working in this repo.",
            )
            .item(
                ItemKind::Bullet,
                5,
                "- Use pnpm, never npm, because the lockfile is pnpm-lock.yaml;\n  \
                 make sure to commit it with every dependency change you make.",
            )
            .item(ItemKind::Bullet, 8, "- Run `cargo test` before committing")
            .item(ItemKind::Code, 9, "```\n# best practices\n```")
            .item(ItemKind::Heading, 12, "## Testing Best Practices")
            .build();
        let d = run(&Filler, &m, "");
        assert_eq!(d.len(), 2);
        assert_eq!(
            d[0].message,
            "filler phrase \"This file provides guidance\""
        );
        assert_eq!(d[0].fixes.len(), 1);
        assert_eq!((d[1].line, d[1].fixes.len()), (6, 0));
    }

    #[test]
    fn custom_phrases() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 1, "- Follow best practices")
            .item(ItemKind::Bullet, 2, "- Be SOLID")
            .build();
        let d = run(&Filler, &m, "phrases: [solid]");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, 2);
    }
}
