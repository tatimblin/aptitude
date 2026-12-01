//! `skill-dependency`: a skill that uses another skill (runs its script, points into its
//! directory, invokes it), and tests that install the one without the other.
//! `skill-mention`: a skill that only names another skill.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::script_src;
use super::{read, FACTS, NO_PRESET};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::refs::inline_spans;
use crate::steering::{Qualifier, RefKind, SourceKind};

const NAME: &str = "skill-dependency";
const MENTION: &str = "skill-mention";

/// Reports, once per pair of skills (A uses B), where A's `.md` files or scripts:
///
/// - name one of B's scripts by file name (`local_routine.py`), when no other skill has a
///   file of that name: A *calls* B;
/// - point into B's directory (`../local-routine/`, `skills/local-routine/`): A calls B;
/// - invoke `/local-routine`: A calls B;
/// - name B in a code span (`` `local-routine` ``): A *mentions* B. A pair with only
///   mentions is left to [`SkillMention`].
///
/// With test coverage, every test that installs A (its `context:` covers A's SKILL.md) but
/// not B is reported when A calls B, at `warning` or the rule's severity if higher: the test
/// runs A without a skill A needs. Changelogs and comments in code are not read.
pub struct SkillDependency;

/// `skill-mention`: a skill whose `.md` files name another skill in a code span
/// (`` `local-routine` ``) but never call it. A fact, off by default (no preset): naming a
/// sibling is usually a hand-off, not a dependency.
pub struct SkillMention;

impl Rule for SkillMention {
    fn name(&self) -> &'static str {
        MENTION
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        NO_PRESET
    }
    fn description(&self) -> &'static str {
        "A skill that names another skill without calling it"
    }
    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        check(ctx, true)
    }
}

impl Rule for SkillDependency {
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
        "A skill that uses another skill; and tests that install it without that skill"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        check(ctx, false)
    }
}

/// Both rules: `mentions` = report the mention-only pairs (`skill-mention`), else the pairs
/// with a call (`skill-dependency`).
fn check(ctx: &Ctx, mentions: bool) -> Vec<Diagnostic> {
    {
        let model = ctx.model;
        let skills = script_src::skills(model);
        if skills.len() < 2 {
            return Vec::new();
        }
        // File name -> skills having a file of that name (any file, tests included).
        let mut owners: HashMap<String, BTreeSet<&str>> = HashMap::new();
        for s in &model.sources {
            let (Some(skill), Some(name)) = (s.skill.as_deref(), s.path.file_name()) else { continue };
            if s.kind != SourceKind::SkillFile && s.kind != SourceKind::Skill {
                continue;
            }
            owners.entry(name.to_string_lossy().to_string()).or_default().insert(skill);
        }
        // Distinctive script names of each skill.
        let scripts: BTreeMap<&str, Vec<String>> = skills
            .iter()
            .map(|(name, dir)| {
                let names = script_src::code_files(model, name, dir)
                    .iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                    .filter(|n| owners.get(n).is_some_and(|o| o.len() == 1) && n.len() > 4)
                    .collect();
                (name.as_str(), names)
            })
            .collect();

        let mut out = Vec::new();
        for (a, a_dir) in &skills {
            let mut files: Vec<PathBuf> = script_src::md_files(model, a);
            files.extend(script_src::code_files(model, a, a_dir));
            // b -> uses, in file/line order.
            let mut uses: BTreeMap<&str, Vec<Use>> = BTreeMap::new();
            for file in &files {
                let Some(raw) = read(ctx, file) else { continue };
                let is_md = file.extension().is_some_and(|e| e == "md");
                // In code, only what runs counts: a comment naming a script is not a call.
                let text = if is_md { raw } else { script_src::blank(&raw, script_src::lang_of(file, &raw)) };
                for (b, b_dir) in &skills {
                    if b == a {
                        continue;
                    }
                    let found = find_uses(&text, is_md, b, b_dir, &scripts[b.as_str()]);
                    let list = uses.entry(b.as_str()).or_default();
                    list.extend(found.into_iter().map(|(line, what, calls)| Use { file: file.clone(), line, what, calls }));
                }
            }
            // `/b` invocations parsed by the model.
            for item in model.items.iter().filter(|i| files.contains(&i.source)) {
                for r in &item.refs {
                    if r.kind == RefKind::Skill && r.qualifier == Some(Qualifier::SlashCommand) {
                        let short = r.value.rsplit(':').next().unwrap_or(&r.value);
                        if let Some((b, _)) = skills.iter().find(|(b, _)| b == short && b != a) {
                            uses.entry(b.as_str()).or_default().push(Use {
                                file: item.source.clone(),
                                line: r.line,
                                what: format!("invokes `/{short}`"),
                                calls: true,
                            });
                        }
                    }
                }
            }
            for (b, mut list) in uses {
                if list.is_empty() {
                    continue;
                }
                list.sort_by(|x, y| (!x.calls, &x.file, x.line).cmp(&(!y.calls, &y.file, y.line)));
                list.dedup_by(|x, y| x.file == y.file && x.line == y.line && x.what == y.what);
                let first = &list[0];
                if first.calls == mentions {
                    continue;
                }
                let verb = if first.calls { "uses" } else { "mentions" };
                let mut d = ctx.diag(
                    if mentions { MENTION } else { NAME },
                    Layer::Fact,
                    &first.file,
                    first.line,
                    format!("{verb} skill `{b}`: {}", first.what),
                );
                d.item_id = model.item_at(&first.file, first.line).map(|i| i.id.clone());
                for u in list.iter().skip(1).take(4) {
                    d.evidence.push(format!("{}:{}: {}", u.file.display(), u.line, u.what));
                }
                out.push(d);
                if !first.calls {
                    continue;
                }
                let Some(cov) = ctx.coverage.filter(|c| c.has_tests()) else { continue };
                let a_md = a_dir.join("SKILL.md");
                let b_md = skills.iter().find(|(n, _)| n == b).map(|(_, d)| d.join("SKILL.md")).unwrap_or_default();
                let b_tests: BTreeSet<&Path> = cov.covers(&b_md).iter().map(|t| t.test_path.as_path()).collect();
                for t in cov.covers(&a_md) {
                    if b_tests.contains(t.test_path.as_path()) {
                        continue;
                    }
                    let mut w = ctx.diag(
                        NAME,
                        Layer::Fact,
                        &first.file,
                        first.line,
                        format!(
                            "{} installs {a} but not {b}, which it calls",
                            t.test_path.display()
                        ),
                    );
                    w.severity = w.severity.max(Severity::Warning);
                    w.item_id = d_item(model, &first.file, first.line);
                    w.evidence.push(format!("add `.claude/skills/{b}` (from: the {b} skill) to the test's context:"));
                    out.push(w);
                }
            }
        }
        out
    }
}

fn d_item(model: &crate::steering::SteeringModel, file: &Path, line: u32) -> Option<String> {
    model.item_at(file, line).map(|i| i.id.clone())
}

struct Use {
    file: PathBuf,
    line: u32,
    what: String,
    /// A call (script, directory, invocation), not just a mention.
    calls: bool,
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// Occurrences of `needle` in `line` not glued to other name characters on either side.
fn has_token(line: &str, needle: &str) -> bool {
    line.match_indices(needle).any(|(at, _)| {
        !line[..at].chars().next_back().is_some_and(word_char)
            && !line[at + needle.len()..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
    })
}

/// Uses of skill `b` in one file: `(line, description, calls)`.
fn find_uses(text: &str, is_md: bool, b: &str, b_dir: &Path, b_scripts: &[String]) -> Vec<(u32, String, bool)> {
    let dir_name = b_dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| b.to_string());
    let dir_forms = [format!("../{dir_name}/"), format!("{}/", b_dir.display())];
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let no = i as u32 + 1;
        if let Some(s) = b_scripts.iter().find(|s| has_token(line, s)) {
            out.push((no, format!("runs its `{s}`"), true));
            continue;
        }
        if let Some(f) = dir_forms.iter().find(|f| line.contains(f.as_str())) {
            out.push((no, format!("points into its directory (`{f}`)"), true));
            continue;
        }
        if is_md && inline_spans(line).iter().any(|s| s.trim() == b) {
            out.push((no, format!("names `{b}`"), false));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{Coverage, TestRef};

    fn repo(chef_md: &str) -> (tempfile::TempDir, crate::steering::SteeringModel) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "skills/ea-chef/SKILL.md", &format!("---\nname: ea-chef\ndescription: d\n---\n# Chef\n\n{chef_md}\n"));
        write(root, "skills/ea-chef/scripts/shopping_list.py", "print(1)\n");
        write(root, "skills/local-routine/SKILL.md", "---\nname: local-routine\ndescription: d\n---\nx\n");
        write(root, "skills/local-routine/scripts/local_routine.py", "print(1)\n");
        write(root, "skills/local-routine/scripts/test/run.py", "x\n");
        write(root, "skills/other/SKILL.md", "---\nname: other\ndescription: d\n---\nRun `scripts/run.py`.\n");
        write(root, "skills/other/scripts/run.py", "print(1)\n");
        let m = crate::steering::build(root, &Default::default()).unwrap();
        (dir, m)
    }

    fn cov(tests: &[(&str, &[&str])]) -> Coverage {
        let mut c = Coverage::default();
        for (t, skills) in tests {
            for s in *skills {
                c.by_source.entry(format!("skills/{s}/SKILL.md").into()).or_default().push(TestRef {
                    test_path: (*t).into(),
                    name: "t".into(),
                });
            }
        }
        c
    }

    #[test]
    fn script_call_and_missing_install() {
        let (_d, m) = repo("Then:\n\n```bash\npython3 \"$LR\"/scripts/local_routine.py add --at x\n```\n");
        let d = run(&SkillDependency, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].message, "uses skill `local-routine`: runs its `local_routine.py`");
        assert_eq!((d[0].line, d[0].severity), (10, Severity::Info));

        let c = cov(&[("tests/ea-chef/week.aptitude.yaml", &["ea-chef"]), ("tests/ea-chef/ok.aptitude.yaml", &["ea-chef", "local-routine"])]);
        let d = run_cov(&SkillDependency, &m, "", Some(&c));
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(d[1].message, "tests/ea-chef/week.aptitude.yaml installs ea-chef but not local-routine, which it calls");
        assert_eq!(d[1].severity, Severity::Warning);
    }

    #[test]
    fn dir_slash_and_mention() {
        let (_d, m) = repo("See `../local-routine/SKILL.md`.\n");
        let d = run(&SkillDependency, &m, "");
        assert_eq!(d[0].message, "uses skill `local-routine`: points into its directory (`../local-routine/`)");
        let (_d, m) = repo("Hand off with `/local-routine`.\n");
        let d = run(&SkillDependency, &m, "");
        assert_eq!(d[0].message, "uses skill `local-routine`: invokes `/local-routine`", "{d:?}");
        let (_d, m) = repo("This needs the `local-routine` skill.\n");
        assert!(run(&SkillDependency, &m, "").is_empty(), "a mention is not a dependency");
        let d = run(&SkillMention, &m, "");
        assert_eq!(d[0].message, "mentions skill `local-routine`: names `local-routine`");
        assert_eq!(d[0].rule, "skill-mention");
        let c = cov(&[("t.aptitude.yaml", &["ea-chef"])]);
        assert!(run_cov(&SkillDependency, &m, "", Some(&c)).is_empty(), "a mention is not a call");
        let (_d, m) = repo("Hand off with `/local-routine`.\n");
        assert!(run(&SkillMention, &m, "").is_empty(), "a call is not reported as a mention");
    }

    #[test]
    fn shared_and_own_names_do_not_count() {
        // `run.py` exists in two skills (other's script, local-routine's test): not distinctive.
        let (_d, m) = repo("Run `scripts/run.py` and `shopping_list.py`; not local_routine.pyc.\n");
        assert!(run(&SkillDependency, &m, "").is_empty());
        // A comment in a script is not a call; a string literal is.
        let (d, _) = repo("x");
        write(d.path(), "skills/ea-chef/scripts/a.py", "# same as local_routine.py\nX = 1\n");
        let m = crate::steering::build(d.path(), &Default::default()).unwrap();
        assert!(run(&SkillDependency, &m, "").is_empty());
        write(d.path(), "skills/ea-chef/scripts/a.py", "CMD = ['python3', '../local-routine/scripts/local_routine.py']\n");
        let m = crate::steering::build(d.path(), &Default::default()).unwrap();
        assert_eq!(run(&SkillDependency, &m, "")[0].line, 1);
    }
}
