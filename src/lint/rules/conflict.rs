//! `conflict`: a prohibition and a directive about the same action that load together.

use std::collections::BTreeSet;

use serde::Deserialize;

use super::{load_groups, params, NO_PRESET};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::Item;

const NAME: &str = "conflict";

/// Pairs of bullets/paragraphs in one load group (see `duplicate`) where one is a prohibition
/// ("never", "don't", "do not", "avoid", "must not", "no longer", outside code spans) and the
/// other has no negation at all, and their content words overlap: Jaccard of stemmed content
/// words (stopwords and polarity words removed) at least `similarity`, with at least
/// `min_shared` words of the prohibited clause in common. The later item (by path, then
/// line) is reported. A word-overlap heuristic: it flags pairs to read side by side, it does
/// not understand them.
///
/// In no preset: on 16 real repos plus a user skills folder, every finding (12 hand-labeled,
/// before and after tuning) was a false positive, mostly two items that agree ("never mix
/// stable and next" beside "keep both on the same stable line"). Enable by name:
/// `rules: conflict: info`.
pub struct Conflict;

/// Parameters of [`Conflict`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ConflictParams {
    /// Minimum Jaccard similarity of stemmed content words (0..=1). Default 0.5.
    pub similarity: f64,
    /// Minimum number of shared content words. Default 2.
    pub min_shared: usize,
}

impl Default for ConflictParams {
    fn default() -> Self {
        Self { similarity: 0.5, min_shared: 2 }
    }
}

impl Rule for Conflict {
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
        NO_PRESET
    }
    fn description(&self) -> &'static str {
        "A prohibition and a directive about the same action, in steering that loads together"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: ConflictParams = match params(ctx, NAME, Layer::Opinion) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let mut out = Vec::new();
        for items in load_groups(ctx.model) {
            let parsed: Vec<Parsed> = items.iter().map(|i| Parsed::new(i)).collect();
            for j in 1..items.len() {
                let best = (0..j)
                    .filter_map(|i| {
                        let (neg, pos) = match (parsed[i].negative, parsed[j].negative) {
                            (true, false) => (&parsed[i], &parsed[j]),
                            (false, true) => (&parsed[j], &parsed[i]),
                            _ => return None,
                        };
                        if pos.any_negation {
                            return None;
                        }
                        let inter = neg.stems.intersection(&pos.stems).count();
                        let union = neg.stems.union(&pos.stems).count();
                        let sim = if union == 0 { 0.0 } else { inter as f64 / union as f64 };
                        let shared: BTreeSet<&String> =
                            neg.prohibited.intersection(&pos.stems).collect();
                        (shared.len() >= p.min_shared && sim >= p.similarity)
                            .then(|| (i, sim, neg.surface(&shared)))
                    })
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                let Some((i, _, words)) = best else { continue };
                let (a, b) = (items[i], items[j]);
                let mut d = ctx.diag(
                    NAME,
                    Layer::Opinion,
                    &b.source,
                    b.lines.0,
                    format!(
                        "may conflict with {}:{}: one says not to {words}, the other says to",
                        a.source.display(),
                        a.lines.0
                    ),
                );
                d.item_id = Some(b.id.clone());
                d.evidence = vec![
                    format!("{}:{}: {}", a.source.display(), a.lines.0, first_line(&a.text)),
                    format!("{}:{}: {}", b.source.display(), b.lines.0, first_line(&b.text)),
                ];
                out.push(d);
            }
        }
        out.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
        out
    }
}

/// An item reduced to its polarity and stemmed content words.
struct Parsed {
    /// Prohibits something (polarity word in its prose, outside code spans).
    negative: bool,
    /// Has any negation at all (incl. a bare "not", "no", "instead"): a directive that also
    /// says what not to do ("use X (not Y)") restates a prohibition rather than contradicting it.
    any_negation: bool,
    /// (surface word, stem) of each content word, in order.
    words: Vec<(String, String)>,
    stems: BTreeSet<String>,
    /// For a negative item: stems of the clauses that carry the prohibition ("Never X - use
    /// Y" prohibits X only).
    prohibited: BTreeSet<String>,
}

impl Parsed {
    fn new(item: &Item) -> Self {
        let prose = strip_code_spans(&item.text);
        let prose_tokens = tokenize(&prose);
        let negative = is_negative(&prose_tokens);
        let any_negation = negative
            || prose_tokens
                .iter()
                .any(|t| matches!(t.as_str(), "not" | "no" | "nor" | "instead" | "rather" | "without"));
        let words = content_words(&tokenize(&item.text));
        let stems = words.iter().map(|(_, s)| s.clone()).collect();
        let prohibited = if negative {
            clauses(&item.text)
                .filter(|c| is_negative(&tokenize(&strip_code_spans(c))))
                .flat_map(|c| content_words(&tokenize(c)))
                .map(|(_, s)| s)
                .collect()
        } else {
            BTreeSet::new()
        };
        Self { negative, any_negation, words, stems, prohibited }
    }

    /// The first surface form of each shared stem, in order of appearance.
    fn surface(&self, shared: &BTreeSet<&String>) -> String {
        let mut seen = BTreeSet::new();
        self.words
            .iter()
            .filter(|(_, s)| shared.contains(s) && seen.insert(s.clone()))
            .map(|(w, _)| w.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Lowercase alphanumeric words; apostrophes (`'`, `’`) are dropped so `don't` is `dont`.
fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Does the item prohibit something: never, don't, do not, avoid, must not, no longer?
fn is_negative(tokens: &[String]) -> bool {
    let has = |w: &str| tokens.iter().any(|t| t == w);
    let pair = |a: &str, b: &str| tokens.windows(2).any(|p| p[0] == a && p[1] == b);
    has("never")
        || has("dont")
        || has("avoid")
        || has("mustnt")
        || pair("do", "not")
        || pair("must", "not")
        || pair("no", "longer")
}

/// Content words of `tokens` (stopwords, polarity words, 1-letter words and numbers removed),
/// as (surface, stem).
fn content_words(tokens: &[String]) -> Vec<(String, String)> {
    tokens
        .iter()
        .filter(|w| !STOPWORDS.contains(&w.as_str()) && !POLARITY.contains(&w.as_str()))
        .filter(|w| w.len() > 1 && !w.chars().all(|c| c.is_ascii_digit()))
        .map(|w| (w.clone(), stem(w)))
        .collect()
}

/// Light stemming: strip one of -ing, -ed, -es, -is, -s, -e, keeping at least 3 letters, so
/// `diagnosing`, `diagnosis` and `diagnose` meet, as do `files` and `file`.
fn stem(word: &str) -> String {
    for suffix in ["ing", "ed", "es", "is", "s", "e"] {
        if let Some(s) = word.strip_suffix(suffix).filter(|s| s.len() >= 3) {
            return s.to_string();
        }
    }
    word.to_string()
}

/// `text` with inline code spans removed (a `DO_NOT_USE` file name is not a prohibition).
fn strip_code_spans(text: &str) -> String {
    text.split('`').step_by(2).collect::<Vec<_>>().join(" ")
}

/// Clauses of `text`: split at sentence and clause punctuation and at a spaced dash.
fn clauses(text: &str) -> impl Iterator<Item = &str> {
    text.split([';', '.', '!', '?', ',', '(', ')', ':', '—', '–', '\n'])
        .flat_map(|c| c.split(" - "))
        .filter(|c| !c.trim().is_empty())
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

/// Words that carry the polarity; removed from content words.
const POLARITY: &[&str] = &["never", "dont", "do", "not", "avoid", "must", "mustnt", "no", "longer"];

const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "always", "an", "and", "any", "are", "as", "at",
    "be", "because", "been", "before", "being", "but", "by", "can", "could", "does", "each",
    "every", "for", "from", "get", "has", "have", "here", "how", "i", "if", "in", "instead",
    "into", "is", "it", "its", "just", "make", "may", "me", "more", "most", "my", "need",
    "needs", "of", "on", "only", "or", "other", "our", "should", "so", "some", "such", "sure",
    "than", "that", "the", "their", "them", "then", "there", "these", "they", "this", "those",
    "to", "too", "until", "use", "used", "using", "very", "via", "was", "we", "were", "what",
    "when", "where", "which", "while", "who", "why", "will", "with", "would", "you", "your",
];

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{ItemKind, Load, SourceKind};

    fn pair(a: &str, b: &str) -> Vec<Diagnostic> {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 3, a)
            .item(ItemKind::Bullet, 9, b)
            .build();
        run(&Conflict, &m, "")
    }

    #[test]
    fn planted_conflict_fires() {
        let d = pair(
            "- Never reboot the eero gateway while diagnosing; it hides the fault.",
            "- Start every diagnosis by rebooting the eero gateway.",
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].line, 9);
        assert_eq!(d[0].severity, Severity::Info);
        assert_eq!(
            d[0].message,
            "may conflict with CLAUDE.md:3: one says not to reboot eero gateway diagnosing, the \
             other says to"
        );
        assert_eq!(d[0].evidence.len(), 2);
    }

    #[test]
    fn different_tools_do_not_conflict() {
        assert!(pair("- Never use npm", "- Use pnpm for installs").is_empty());
    }

    #[test]
    fn two_prohibitions_do_not_conflict() {
        assert!(pair(
            "- Never reboot the eero gateway while diagnosing.",
            "- Don't reboot the eero gateway during a diagnosis.",
        )
        .is_empty());
    }

    #[test]
    fn agreeing_restatements_do_not_conflict() {
        // Real false positives from a skills repo: a rule and a checklist entry saying the
        // same thing, and a file name that merely contains DO_NOT_USE.
        let rule = "1. **NEVER hard delete** - Always soft delete with `deleted_at`/`deleted_by`";
        assert!(pair(rule, "- [ ] Soft delete: sets `deleted_at` and `deleted_by` (not hard delete)").is_empty());
        assert!(pair(rule, "- [ ] Soft delete columns confirmed (`deleted_at`, `deleted_by`)").is_empty());
        assert!(pair(
            "2. **NEVER use `as` casts** - Use `satisfies` instead",
            "- [ ] No `as` casts - use `satisfies` instead"
        )
        .is_empty());
        assert!(pair(
            "- ~1000+ field definitions in JSON files",
            "- `src/fields/Fields_DO_NOT_USE.json` - All field definitions"
        )
        .is_empty());
    }

    #[test]
    fn polarity_and_stemming() {
        for neg in ["Don't push", "do not push", "Avoid pushes", "You must not push", "No longer pushed", "Don’t"] {
            assert!(is_negative(&tokenize(neg)), "{neg}");
        }
        for pos in ["Push often", "Do push", "Note the knot", "No push is fine"] {
            assert!(!is_negative(&tokenize(pos)), "{pos}");
        }
        assert_eq!(stem("rebooting"), "reboot");
        assert_eq!(stem("diagnosing"), stem("diagnosis"));
        assert_eq!(stem("pushes"), "push");
        assert_eq!(stem("is"), "is");
    }

    #[test]
    fn only_within_a_load_group() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(ItemKind::Bullet, 3, "- Never reboot the eero gateway while diagnosing.")
            .source("net/CLAUDE.md", SourceKind::ClaudeMd)
            .load(Load::OnRead { dir: "net".into() })
            .item(ItemKind::Bullet, 2, "- Start every diagnosis by rebooting the eero gateway.")
            .skill("skills/s")
            .item(ItemKind::Paragraph, 5, "Start every diagnosis by rebooting the eero gateway.")
            .build();
        assert!(run(&Conflict, &m, "").is_empty());
        // Within one skill (SKILL.md + a reference) it fires.
        let m = ModelBuilder::new(dir.path())
            .skill("skills/s")
            .item(ItemKind::Paragraph, 5, "Start every diagnosis by rebooting the eero gateway.")
            .skill_file("skills/s", "references/net.md")
            .item(ItemKind::Bullet, 2, "- Never reboot the eero gateway while diagnosing.")
            .build();
        let d = run(&Conflict, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].path, std::path::Path::new("skills/s/references/net.md"));
    }
}
