//! `modality-weakened` (diff): an item that lost a strong imperative (never, must, always,
//! don't) and gained a hedge (try not to, avoid, where possible, prefer, unless).

use super::{params, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::lint::diff::{self, match_items};
use crate::steering::ItemKind;

const NAME: &str = "modality-weakened";

const STRONG: &[&str] = &[
    "never", "must", "must not", "always", "don't", "do not", "cannot", "can't", "required", "only", "mandatory",
];
const WEAK: &[&str] = &[
    "try to", "try not to", "avoid", "where possible", "if possible", "when possible", "prefer", "should",
    "consider", "unless", "ideally", "if you can", "generally", "usually", "may", "optionally",
];

/// With a base: a matched item (same id, or same section and similar text) whose count of
/// `strong` terms dropped while its count of `weak` terms rose. The sentence before and
/// after is shown. Both word lists are params (`strong:`, `weak:`; each replaces its
/// default); a term matches as whole words, case-insensitively.
pub struct ModalityWeakened;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct P {
    strong: Option<Vec<String>>,
    weak: Option<Vec<String>>,
}

impl Rule for ModalityWeakened {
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
        "An item whose imperative got weaker since the base (never → try not to, must → should)"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let Some(base) = ctx.base else { return Vec::new() };
        let p: P = match params(ctx, NAME, Layer::Fact) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let list = |v: &Option<Vec<String>>, def: &[&str]| -> Vec<Vec<String>> {
            match v {
                Some(v) => v.iter().map(|t| diff::words(t)).filter(|w| !w.is_empty()).collect(),
                None => def.iter().map(|t| diff::words(t)).collect(),
            }
        };
        let strong = list(&p.strong, STRONG);
        let weak = list(&p.weak, WEAK);
        let d = match_items(base, ctx.model);
        let mut out = Vec::new();
        for (b, h) in d.changed() {
            if !matches!(h.kind, ItemKind::Bullet | ItemKind::Paragraph | ItemKind::Heading | ItemKind::Table)
                || !super::is_md_path(&h.source)
            {
                continue;
            }
            let (bw, hw) = (diff::words(&b.text), diff::words(&h.text));
            let (s0, s1) = (count(&bw, &strong), count(&hw, &strong));
            let (w0, w1) = (count(&bw, &weak), count(&hw, &weak));
            if s1 >= s0 || w1 <= w0 {
                continue;
            }
            let (before, after) = changed_sentence(&b.text, &h.text, &strong);
            let mut diag = ctx.diag(
                NAME,
                Layer::Fact,
                &h.source,
                h.lines.0,
                format!("imperative weakened: \"{}\" → \"{}\"", clip(&before, 70), clip(&after, 70)),
            );
            diag.item_id = Some(h.id.clone());
            diag.evidence.push(format!(
                "strong terms {s0} → {s1}, hedges {w0} → {w1} (word lists: rules.{NAME}.strong / .weak)"
            ));
            out.push(diag);
        }
        out
    }
}

fn count(words: &[String], terms: &[Vec<String>]) -> usize {
    terms
        .iter()
        .map(|t| words.windows(t.len()).filter(|w| w.iter().zip(t).all(|(a, b)| a == b)).count())
        .sum()
}

fn sentences(text: &str) -> Vec<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in flat.chars() {
        cur.push(c);
        if matches!(c, '.' | '!' | '?' | ';') {
            let s = cur.trim().to_string();
            if !s.is_empty() {
                out.push(s);
            }
            cur.clear();
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// The first base sentence with a strong term that is gone, and the current sentence most
/// like it (by word overlap, or the only new sentence).
fn changed_sentence(before: &str, after: &str, strong: &[Vec<String>]) -> (String, String) {
    let bs = sentences(before);
    let hs = sentences(after);
    let gone: Vec<&String> = bs.iter().filter(|s| !hs.contains(s)).collect();
    let new: Vec<&String> = hs.iter().filter(|s| !bs.contains(s)).collect();
    let b = gone
        .iter()
        .find(|s| count(&diff::words(s), strong) > 0)
        .or(gone.first())
        .map(|s| s.to_string())
        .unwrap_or_else(|| before.to_string());
    let bw = diff::word_set(&b);
    let h = if new.len() == 1 {
        new[0].clone()
    } else {
        new.iter()
            .max_by(|x, y| {
                diff::jaccard(&bw, &diff::word_set(x)).partial_cmp(&diff::jaccard(&bw, &diff::word_set(y))).unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|s| s.to_string())
            .unwrap_or_else(|| after.to_string())
    };
    (strip_md(&b), strip_md(&h))
}

fn strip_md(s: &str) -> String {
    s.trim_start_matches(['-', '*', ' ']).replace("**", "")
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const FM: &str = "---\nname: chef\ndescription: d\n---\n# Chef\n\n## Ground rules\n\n";

    #[test]
    fn never_to_avoid() {
        let base = format!("{FM}- **Never order, buy or send anything.** Sending the list elsewhere is a separate,\n  later step.\n- **Ask, don't guess.** Never invent an ingredient list for a dish the user cooks.\n");
        let head = format!("{FM}- **Avoid ordering, buying or sending anything where possible.** Sending the list elsewhere is a separate,\n  later step.\n- **Ask, don't guess.** Try not to invent an ingredient list for a dish the user cooks unless it is a common one.\n");
        let (_b, _h, bm, hm) = two_trees(&[("skills/chef/SKILL.md", &base)], &[("skills/chef/SKILL.md", &head)]);
        let d = run_base(&ModalityWeakened, &bm, &hm, "");
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(d[0].message, "imperative weakened: \"Never order, buy or send anything.\" → \"Avoid ordering, buying or sending anything where possible.\"");
        assert!(d[1].message.contains("\"Never invent"), "{}", d[1].message);
        // Custom lists replace the defaults.
        assert!(run_base(&ModalityWeakened, &bm, &hm, "strong: [must]").is_empty());
        // Strengthening is not reported.
        assert!(run_base(&ModalityWeakened, &hm, &bm, "").is_empty());
    }
}
