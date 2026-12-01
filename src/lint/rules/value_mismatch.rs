//! `value-mismatch`: two items that load together state different values for the same
//! setting ("planning day (Sunday ...)" vs "planning day (Saturday ...)").

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;

use super::{load_groups, params, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::lint::diff::{self, match_items};
use crate::steering::Item;

const NAME: &str = "value-mismatch";

/// Within each group of steering that loads together (each skill's `.md` files; the
/// always-loaded files), every value an item states — a weekday, a duration (`14 days`), a
/// number, a short double-quoted literal — with the setting it is about: up to four content
/// words before it in the same sentence, and the setting noun (the word right after a bare
/// number, else the last word before the value; a bare number without a noun after it is
/// skipped, and years are not values). Two items whose values of one kind differ,
/// with the same setting noun and at least `min_shared` (default 2) setting words in common,
/// are reported, unless each item also states the other's value. `kinds:` picks the value
/// kinds (default `[weekday, duration, literal]`; add `number` for bare counts).
///
/// Link targets, code spans, URLs, ratios (`16:9`), times, dates, versions and step numbers
/// are not values. With a base (`lint --base`, `check --changed`), only pairs with an item
/// that is new or changed since the base are reported.
pub struct ValueMismatch;

#[derive(Debug, serde::Deserialize)]
#[serde(default)]
struct P {
    min_shared: usize,
    kinds: Vec<Kind>,
}

impl Default for P {
    fn default() -> Self {
        // Bare numbers are opt-in: on 35 real commits every number pair was two different
        // parameters described alike ("tilt turn 50" vs "tilt turn 30").
        Self { min_shared: 2, kinds: vec![Kind::Weekday, Kind::Duration, Kind::Literal] }
    }
}

impl Rule for ValueMismatch {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Threshold
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "Two items loaded together that state different values for the same setting"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: P = match params(ctx, NAME, Layer::Threshold) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let touched = ctx.base.map(|b| {
            match_items(b, ctx.model).touched_ids().into_iter().map(str::to_string).collect::<BTreeSet<String>>()
        });
        let mut out = Vec::new();
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for group in load_groups(ctx.model) {
            let vals: Vec<(&Item, Vec<Value>)> = group
                .iter()
                .map(|i| (*i, values(&i.text).into_iter().filter(|v| p.kinds.contains(&v.kind)).collect::<Vec<_>>()))
                .filter(|(_, v)| !v.is_empty())
                .collect();
            for (x, (a, av)) in vals.iter().enumerate() {
                for (b, bv) in vals.iter().skip(x + 1) {
                    if a.text == b.text {
                        continue;
                    }
                    if let Some(t) = &touched {
                        if !t.contains(&a.id) && !t.contains(&b.id) {
                            continue;
                        }
                    }
                    for va in av {
                        let Some(vb) = bv.iter().find(|vb| {
                            vb.kind == va.kind
                                && vb.value != va.value
                                && vb.noun == va.noun
                                && vb.ctx.intersection(&va.ctx).count() >= p.min_shared
                        }) else {
                            continue;
                        };
                        // Each item also states the other's value: a list of options, not a clash.
                        if av.iter().any(|v| v.kind == vb.kind && v.value == vb.value)
                            || bv.iter().any(|v| v.kind == va.kind && v.value == va.value)
                        {
                            continue;
                        }
                        if !seen.insert((a.id.clone(), b.id.clone())) {
                            break;
                        }
                        // Report on the touched item when there is one, else the later one.
                        let (here, hv, there, tv) = match &touched {
                            Some(t) if t.contains(&a.id) && !t.contains(&b.id) => (a, va, b, vb),
                            _ => (b, vb, a, va),
                        };
                        let setting: Vec<&str> = hv.ctx_words.iter().map(String::as_str).collect();
                        let mut d = ctx.diag(
                            NAME,
                            Layer::Threshold,
                            &here.source,
                            here.lines.0,
                            format!(
                                "\"{}\": {} here, {} in {}:{}",
                                setting.join(" "),
                                hv.shown,
                                tv.shown,
                                there.source.display(),
                                there.lines.0
                            ),
                        );
                        d.item_id = Some(here.id.clone());
                        out.push(d);
                        break;
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Weekday,
    Duration,
    Number,
    Literal,
}

#[derive(Debug, Clone)]
struct Value {
    kind: Kind,
    /// Normalized value (`sunday`, `14 day`, `3`, `other`).
    value: String,
    /// As written.
    shown: String,
    /// The setting noun.
    noun: String,
    /// Setting words (content words before the value, and the noun).
    ctx: BTreeSet<String>,
    /// Setting words in text order, for the message.
    ctx_words: Vec<String>,
}

const WEEKDAYS: &[&str] = &["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
const UNITS: &[&str] = &["second", "minute", "hour", "day", "week", "month", "year"];
const NUMBER_WORDS: &[&str] = &["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "twelve"];

fn noise() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(concat!(
            r"\[[^\]]*\]\([^)]*\)|\]\([^)]*\)|`[^`]*`|https?://\S+|<[^>]+>|#[\w-]+",
            r"|\b\d+(?:[:/x×]\d+)+\b|\bv?\d+(?:\.\d+){1,3}\b|\b\d{4}-\d\d(?:-\d\d)?\S*",
            r"|(?m)^\s*(?:[-*]\s+)?\d{1,3}[.)]\s"
        ))
        .unwrap()
    })
}

/// The values an item states, with their settings.
fn values(text: &str) -> Vec<Value> {
    let clean = noise().replace_all(text, " ");
    let mut out = Vec::new();
    for sentence in clean.split(['.', ';', '!', '?', '\n']).filter(|s| !s.trim().is_empty()) {
        let toks = diff::words(sentence);
        let quoted = quoted_literals(sentence);
        for (i, w) in toks.iter().enumerate() {
            let (kind, value, shown, unit_len) = if WEEKDAYS.contains(&w.trim_end_matches('s')) {
                (Kind::Weekday, w.trim_end_matches('s').to_string(), w.clone(), 0)
            } else if let Some(n) = number(w) {
                match toks.get(i + 1).map(|u| u.trim_end_matches('s')) {
                    Some(u) if UNITS.contains(&u) => (Kind::Duration, format!("{n} {u}"), format!("{w} {}", toks[i + 1]), 1),
                    _ if w.chars().all(|c| c.is_ascii_digit()) => (Kind::Number, n.to_string(), w.clone(), 0),
                    _ => continue,
                }
            } else {
                continue;
            };
            let before: Vec<String> = toks[..i].iter().rev().filter(|t| is_setting_word(t)).take(4).cloned().collect::<Vec<_>>().into_iter().rev().collect();
            let after = toks.get(i + 1 + unit_len).filter(|t| is_setting_word(t)).cloned();
            let noun = match (&kind, &after) {
                (Kind::Number, Some(a)) => a.clone(),
                // A bare number counts only with the noun it counts ("3 runs"): a number
                // after its noun ("tilt 30", "frame 5") is a parameter, not a setting.
                (Kind::Number, None) => continue,
                _ => match before.last() {
                    Some(b) => b.clone(),
                    None => continue,
                },
            };
            let mut ctx_words = before.clone();
            if kind == Kind::Number {
                if let Some(a) = &after {
                    ctx_words.push(a.clone());
                }
            }
            out.push(Value { kind, value, shown, noun, ctx: ctx_words.iter().cloned().collect(), ctx_words });
        }
        for (at, lit) in quoted {
            let prefix = &sentence[..at];
            let before: Vec<String> =
                diff::words(prefix).into_iter().rev().filter(|t| is_setting_word(t)).take(4).collect::<Vec<_>>().into_iter().rev().collect();
            let Some(noun) = before.last().cloned() else { continue };
            out.push(Value {
                kind: Kind::Literal,
                value: lit.to_lowercase(),
                shown: format!("\"{lit}\""),
                noun,
                ctx: before.iter().cloned().collect(),
                ctx_words: before,
            });
        }
    }
    out
}

fn number(w: &str) -> Option<u32> {
    if let Some(n) = NUMBER_WORDS.iter().position(|x| *x == w) {
        return Some(if n == 10 { 12 } else { n as u32 + 1 });
    }
    // Years are dates, not settings.
    let n: u32 = (w.len() <= 4 && w.chars().all(|c| c.is_ascii_digit())).then(|| w.parse().ok()).flatten()?;
    (!(1900..=2100).contains(&n) || w.len() < 4).then_some(n)
}

fn is_setting_word(w: &str) -> bool {
    w.chars().count() >= 3
        && !diff::STOPWORDS.contains(&w)
        && !w.chars().all(|c| c.is_ascii_digit())
        && !WEEKDAYS.contains(&w.trim_end_matches('s'))
        && !NUMBER_WORDS.contains(&w)
}

/// `(byte offset, text)` of short double-quoted literals (1-4 words).
fn quoted_literals(s: &str) -> Vec<(usize, String)> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r#""([^"\n]{1,40})"|“([^”\n]{1,40})”"#).unwrap());
    r.captures_iter(s)
        .filter_map(|c| {
            let m = c.get(1).or_else(|| c.get(2))?;
            let words = m.as_str().split_whitespace().count();
            (1..=4).contains(&words).then(|| (c.get(0).unwrap().start(), m.as_str().trim().to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const FM: &str = "---\nname: chef\ndescription: d\n---\n# Chef\n\n";

    #[test]
    fn weekday_mismatch_across_skill_files() {
        let skill = format!("{FM}## Run\n\n- On the user's planning day (Sunday unless the state says otherwise), ask.\n");
        let refm = "# Planning\n\n## Planning day\n\nOn the user's planning day (Saturday unless the state says otherwise), if next week has no plan, ask.\n";
        let (_b, _h, bm, hm) = two_trees(
            &[("skills/chef/SKILL.md", &skill), ("skills/chef/references/planning.md", "# Planning\n")],
            &[("skills/chef/SKILL.md", &skill), ("skills/chef/references/planning.md", refm)],
        );
        let d = run(&ValueMismatch, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].message, "\"planning day\": saturday here, sunday in skills/chef/SKILL.md:9");
        // With a base where only the SKILL.md item exists, the new item is the one reported.
        assert_eq!(run_base(&ValueMismatch, &bm, &hm, "").len(), 1);
        // Nothing changed: nothing reported against a base.
        assert!(run_base(&ValueMismatch, &hm, &hm, "").is_empty());
    }

    #[test]
    fn noise_is_not_a_value() {
        let t = "- See [step 2](#step-2), a 16:9 frame, v1.2.3 and 2024-01-02 at 10:30.\n";
        assert!(values(t).iter().all(|v| v.kind != Kind::Number), "{:?}", values(t));
        assert!(values("Tilt the plane 30 degrees in 2025.").iter().all(|v| v.value != "2025"));
        assert!(values("Set the tilt to 30.").is_empty());
        let v = values("Wait 14 days before the reminder fires.");
        assert_eq!(v[0].kind, Kind::Duration);
        assert_eq!(v[0].value, "14 day");
        // Each side names both: a list of options.
        let skill = format!("{FM}- Run the backup job every Sunday or Monday morning.\n- Run the backup job every Monday morning.\n");
        let (_b, _h, _bm, hm) = two_trees(&[], &[("skills/chef/SKILL.md", &skill)]);
        assert!(run(&ValueMismatch, &hm, "").is_empty());
    }
}
