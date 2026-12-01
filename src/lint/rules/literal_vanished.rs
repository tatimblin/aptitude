//! `literal-vanished` (diff): a skill's markdown names a literal (`` `unparsed` ``) that one
//! of its scripts had as a string at the base and none of its scripts has now.

use std::collections::BTreeSet;
use std::path::Path;

use super::script_src::{self, blank, lang_of};
use super::FACTS;
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::refs::inline_spans;
use crate::steering::SteeringModel;

const NAME: &str = "literal-vanished";

/// With a base, per skill: identifier-shaped code spans in the skill's `.md` files (4+
/// characters; snake_case, kebab-case or camelCase, or a lowercase word that is not a common
/// one) that were a quoted string literal (`"unparsed"`, `'unparsed'`) in one of the
/// skill's scripts at the base, in a script that still exists, and are a quoted literal in
/// none of its scripts now: an output key, mode or field the markdown still promises was
/// renamed or dropped. Comments and docstrings are not read; test files are skipped.
pub struct LiteralVanished;

impl Rule for LiteralVanished {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "A literal a skill's markdown names that its scripts had at the base and no longer have"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let Some(base) = ctx.base else { return Vec::new() };
        let mut out = Vec::new();
        for (skill, dir) in script_src::skills(ctx.model) {
            let base_code = script_src::code_files(base, &skill, &dir);
            if base_code.is_empty() {
                continue;
            }
            let now_code: Vec<_> = script_src::code_files(ctx.model, &skill, &dir);
            let now_src: Vec<String> = now_code.iter().filter_map(|p| code(ctx.model, p)).collect();
            let mut seen = BTreeSet::new();
            for md in script_src::md_files(ctx.model, &skill) {
                let Some(text) = super::read(ctx, &md) else { continue };
                for (n, line) in text.lines().enumerate() {
                    for span in inline_spans(line) {
                        let ident = span.trim();
                        if !identifier_shaped(ident) || seen.contains(ident) {
                            continue;
                        }
                        // Base scripts that had it and still exist.
                        let Some(had) = base_code.iter().find(|p| {
                            now_code.contains(p) && code(base, p).is_some_and(|s| quoted(&s, ident))
                        }) else {
                            continue;
                        };
                        if now_src.iter().any(|s| quoted(s, ident)) {
                            continue;
                        }
                        seen.insert(ident.to_string());
                        let rel = had.strip_prefix(&dir).unwrap_or(had);
                        let mut d = ctx.diag(
                            NAME,
                            Layer::Fact,
                            &md,
                            n as u32 + 1,
                            format!("`{ident}` was a string in {} at the base; no script of `{skill}` has it now", rel.display()),
                        );
                        d.item_id = ctx.model.item_at(&md, n as u32 + 1).map(|i| i.id.clone());
                        out.push(d);
                    }
                }
            }
        }
        out
    }
}

/// The file's code with comments and docstrings blanked.
fn code(model: &SteeringModel, rel: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(model.root.join(rel)).ok()?;
    Some(blank(&raw, lang_of(rel, &raw)))
}

fn quoted(src: &str, ident: &str) -> bool {
    ['"', '\'', '`'].iter().any(|q| src.contains(&format!("{q}{ident}{q}")))
}

/// 4+ characters of `[A-Za-z0-9_-]` starting with a letter or `_`; snake, kebab or camel
/// case, or a lowercase word that is not common.
fn identifier_shaped(s: &str) -> bool {
    let mut chars = s.chars();
    if s.chars().count() < 4
        || !chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        || s.starts_with('-')
    {
        return false;
    }
    let cased = s.contains('_')
        || s.contains('-')
        || s.chars().skip(1).any(|c| c.is_ascii_uppercase()) && s.chars().any(|c| c.is_ascii_lowercase());
    if cased {
        return true;
    }
    s.chars().all(|c| c.is_ascii_lowercase()) && !COMMON.split_whitespace().any(|w| w == s)
}

/// Common English and programming words: as a bare code span they name a concept, not a
/// literal of one script.
const COMMON: &str = "
able about above action actions active after again agent agents alias align all also always
amount ansi answer apply args array arrow async auto back background base before begin below
best body bold book bool boolean border both bottom branch break browser buffer build button
cache call calls camera cancel case cell cells center change changes channel char check child
chunk class clean clear click client clip clock close code color colors column columns command
commands comment commit config content context copy core count cover create current cursor data
date dates debug default delay delete depth description diff dir disk display done down draft
duration edit else empty enabled end entry env error errors event events exact example exit
expected export extra false fast field fields file files fill filter final find first fixed flag
flags float focus folder font footer force form format frame frames from full function global
group groups hash head header headers height help hidden high hint history hold home hook hooks
host hour hours html icon image images import index info init inline input insert inside install
item items json just keep key keys kind label labels large last later layer layout left length
level library light limit line lines link links list load local lock logs long loop main make
manual mark match max media memory menu merge message messages meta method middle min minutes
mode model modules month more move name names need never next node none normal note notes null
number object offset okay once only open option options order other output over owner page pages
panel parent parse part pass password path pattern pause pending plan plans play plugin point
port position post prefix press preview primary print private process project prompt public
push query queue quiet quit random range rate read ready real reason record redo reference
refresh regex release reload remote remove render repeat reply report request required reset
response rest result results resume return review right role root round rows rule rules run
running safe sample save scale scene schema scope screen script scripts search second section
seed select send server session sessions settings setup shape shell short show side sign silent
single size skip slow small sort sound source space speed split stack stage start state status
step steps stop store stream string strings style sub success summary sync table tabs tags task
tasks temp template term test tests text theme then thing time timeout title today token tokens
tool tools total trace track true type types undo unit unknown update upload usage user value
values verbose version video view visible wait warn warning watch week what when where width
window word words work write year yes zone zoom
";

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const MD: &str = "---\nname: chef\ndescription: d\n---\n# Chef\n\nReview `unparsed` in the output and the `cursor`.\n";

    #[test]
    fn renamed_output_key() {
        let (_b, _h, bm, hm) = two_trees(
            &[("skills/chef/SKILL.md", MD), ("skills/chef/scripts/list.py", "print({\"unparsed\": unparsed, \"cursor\": 1})\n")],
            &[("skills/chef/SKILL.md", MD), ("skills/chef/scripts/list.py", "print({\"unmatched\": unparsed})\n")],
        );
        let d = run_base(&LiteralVanished, &bm, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].message, "`unparsed` was a string in scripts/list.py at the base; no script of `chef` has it now");
        assert_eq!((d[0].line, d[0].severity), (7, Severity::Warning));
        // A script that was deleted, not edited: not this rule's business.
        let (_b, _h, bm, hm) = two_trees(
            &[("skills/chef/SKILL.md", MD), ("skills/chef/scripts/list.py", "print({\"unparsed\": 1})\n")],
            &[("skills/chef/SKILL.md", MD), ("skills/chef/scripts/other.py", "print(1)\n")],
        );
        assert!(run_base(&LiteralVanished, &bm, &hm, "").is_empty());
    }

    #[test]
    fn shapes() {
        assert!(identifier_shaped("unparsed") && identifier_shaped("output_key") && identifier_shaped("dry-run"));
        assert!(identifier_shaped("maxItems"));
        assert!(!identifier_shaped("cursor") && !identifier_shaped("abc") && !identifier_shaped("--flag"));
        assert!(!identifier_shaped("a.py") && !identifier_shaped("ALL"));
    }
}
