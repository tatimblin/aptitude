//! `orphan-file`: a skill reference or script that nothing reachable from `SKILL.md` mentions.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use super::{items_of, read, strip_prefixes, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::SourceKind;

const NAME: &str = "orphan-file";

/// For each skill, the `.md` files and files under `scripts/` that are not mentioned by
/// `SKILL.md` or by any `.md` file it (transitively) mentions.
///
/// A file counts as mentioned when a ref value (any kind, fenced or not, with `$SKILL_DIR/`
/// style prefixes stripped) equals or ends with its skill-relative path, has the same file
/// name, or when its skill-relative path (or its path relative to the mentioning file)
/// appears verbatim in the mentioning file's text on disk. Mentioned files are followed in
/// turn, scripts included (a wrapper script that execs a sibling leads to it). Assets, plugin metadata, hooks, caches, `node_modules`, changelogs, licenses and
/// tests are never reported.
pub struct OrphanFile;

impl Rule for OrphanFile {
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
        "A skill file that SKILL.md never leads to, so the agent may never find it"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let model = ctx.model;
        let mut out = Vec::new();
        for skill_md in model.sources.iter().filter(|s| s.kind == SourceKind::Skill) {
            let Some(name) = skill_md.skill.as_deref() else {
                continue;
            };
            let dir = skill_md
                .path
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf();

            // Candidates: (repo-relative path, skill-relative path).
            let mut pending: Vec<(PathBuf, String)> = model
                .sources
                .iter()
                .filter(|s| s.kind == SourceKind::SkillFile && s.skill.as_deref() == Some(name))
                .filter_map(|s| {
                    let rel = s.path.strip_prefix(&dir).ok()?;
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    is_candidate(&rel).then(|| (s.path.clone(), rel))
                })
                .collect();

            let mut queue = VecDeque::from([skill_md.path.clone()]);
            let mut visited = HashSet::new();
            while let Some(file) = queue.pop_front() {
                if pending.is_empty() {
                    break;
                }
                if !visited.insert(file.clone()) {
                    continue;
                }
                let values: Vec<&str> = items_of(model, &file)
                    .flat_map(|i| i.refs.iter())
                    .map(|r| strip_prefixes(&r.value))
                    .collect();
                let raw = read(ctx, &file).unwrap_or_default();
                let file_dir = file.parent().unwrap_or(Path::new(""));
                pending.retain(|(path, rel)| {
                    // Also the path relative to the mentioning file (`$SCRIPT_DIR/run.js` in
                    // `scripts/main.sh` names `scripts/run.js`).
                    let local = path
                        .strip_prefix(file_dir)
                        .ok()
                        .map(|p| p.to_string_lossy().replace('\\', "/"));
                    let hit = values.iter().any(|v| mentions(v, rel))
                        || raw.contains(rel.as_str())
                        || local.is_some_and(|l| contains_path(&raw, &l));
                    if hit {
                        queue.push_back(path.clone());
                    }
                    !hit
                });
            }

            for (path, rel) in pending {
                let skill_md_name = skill_md
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let mut d = ctx.diag(
                    NAME,
                    Layer::Fact,
                    &path,
                    0,
                    format!(
                        "`{rel}` isn't mentioned by {skill_md_name} or anything it links to; \
                         the agent may never find it"
                    ),
                );
                d.evidence.push(format!("skill: {name}"));
                out.push(d);
            }
        }
        out
    }
}

/// True if a ref value refers to the skill-relative file `rel`.
fn mentions(value: &str, rel: &str) -> bool {
    let value = value.trim_end_matches('/');
    if value == rel || value.ends_with(&format!("/{rel}")) || value.contains(rel) {
        return true;
    }
    let file = |p: &str| Path::new(p).file_name().map(|f| f.to_os_string());
    file(value).is_some() && file(value) == file(rel)
}

/// True if `text` contains `path` not preceded by a name character (so `run.js` does not
/// match inside `prerun.js`).
fn contains_path(text: &str, path: &str) -> bool {
    text.match_indices(path).any(|(at, _)| {
        !text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
    })
}

/// True if a skill-relative path is a file whose discoverability matters.
fn is_candidate(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let file = *parts.last().unwrap_or(&"");
    let ignored_dir = |d: &&str| {
        matches!(
            *d,
            "assets"
                | ".claude-plugin"
                | "hooks"
                | "__pycache__"
                | "node_modules"
                | "test"
                | "tests"
                | "__tests__"
        )
    };
    if parts[..parts.len() - 1].iter().any(ignored_dir) {
        return false;
    }
    if file.ends_with(".pyc")
        || file == "CHANGELOG.md"
        || file.starts_with("LICENSE")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file == "SKILL.md"
    {
        return false;
    }
    rel.ends_with(".md") || rel.starts_with("scripts/")
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{ItemKind, Qualifier, RefKind, Resolved};

    #[test]
    fn candidates() {
        assert!(is_candidate("references/x.md"));
        assert!(is_candidate("scripts/run.py"));
        assert!(is_candidate("notes.md"));
        assert!(!is_candidate("assets/template.md"));
        assert!(!is_candidate("scripts/__pycache__/x.pyc"));
        assert!(!is_candidate("scripts/test/run.sh"));
        assert!(!is_candidate("scripts/x.test.js"));
        assert!(!is_candidate("CHANGELOG.md"));
        assert!(!is_candidate("LICENSE.md"));
        assert!(!is_candidate("data.json"));
        assert!(!is_candidate("node_modules/a/README.md"));
    }

    #[test]
    fn transitive_mentions_and_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "skills/s/SKILL.md",
            "---\nname: s\n---\nSee `references/a.md`.\n",
        );
        write(root, "skills/s/references/a.md", "Then read `b.md`.\n");
        write(
            root,
            "skills/s/references/b.md",
            "Leaf. Mentions references/c.md in prose\n",
        );
        write(root, "skills/s/references/c.md", "c\n");
        write(root, "skills/s/references/orphan.md", "nobody links here\n");
        let mut sd = rf(RefKind::Script, "scripts/build.sh", 5, Resolved::Exists);
        sd.qualifier = Some(Qualifier::SkillDir);
        let m = ModelBuilder::new(root)
            .skill("skills/s")
            .item_refs(
                ItemKind::Paragraph,
                4,
                "See `references/a.md`.",
                vec![rf(RefKind::Path, "references/a.md", 4, Resolved::Exists)],
            )
            .item_refs(
                ItemKind::Code,
                5,
                "```\n$SKILL_DIR/scripts/build.sh\n```",
                {
                    sd.in_fence = true;
                    vec![sd]
                },
            )
            .skill_file("skills/s", "references/a.md")
            .item_refs(
                ItemKind::Paragraph,
                1,
                "Then read `b.md`.",
                vec![rf(RefKind::Path, "b.md", 1, Resolved::Exists)],
            )
            .skill_file("skills/s", "references/b.md")
            .skill_file("skills/s", "references/c.md")
            .skill_file("skills/s", "references/orphan.md")
            .skill_file("skills/s", "scripts/build.sh")
            .skill_file("skills/s", "scripts/unused.py")
            .skill_file("skills/s", "assets/template.md")
            .build();
        let d = run(&OrphanFile, &m, "");
        let paths: Vec<_> = d
            .iter()
            .map(|d| d.path.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            paths,
            vec![
                "skills/s/references/orphan.md",
                "skills/s/scripts/unused.py"
            ]
        );
        assert!(d[0]
            .message
            .starts_with("`references/orphan.md` isn't mentioned by SKILL.md"));
        assert_eq!(d[0].severity, Severity::Info);
    }

    #[test]
    fn script_run_by_a_mentioned_script_is_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "skills/s/SKILL.md", "Run `scripts/boot.sh`.\n");
        write(
            root,
            "skills/s/scripts/boot.sh",
            "#!/bin/sh\nexec node \"$SCRIPT_DIR/main.js\" \"$@\"\n",
        );
        write(root, "skills/s/scripts/main.js", "x\n");
        write(root, "skills/s/scripts/other.js", "x\n");
        let m = ModelBuilder::new(root)
            .skill("skills/s")
            .item_refs(
                ItemKind::Paragraph,
                1,
                "Run `scripts/boot.sh`.",
                vec![rf(RefKind::Script, "scripts/boot.sh", 1, Resolved::Exists)],
            )
            .skill_file("skills/s", "scripts/boot.sh")
            .skill_file("skills/s", "scripts/main.js")
            .skill_file("skills/s", "scripts/other.js")
            .build();
        let d = run(&OrphanFile, &m, "");
        let paths: Vec<_> = d
            .iter()
            .map(|d| d.path.to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, vec!["skills/s/scripts/other.js"]);
        assert!(contains_path("x \"$D/main.js\"", "main.js"));
        assert!(!contains_path("premain.js", "main.js"));
    }

    #[test]
    fn mention_from_unreachable_file_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "skills/s/SKILL.md", "nothing\n");
        write(root, "skills/s/references/x.md", "see references/y.md\n");
        write(root, "skills/s/references/y.md", "y\n");
        let m = ModelBuilder::new(root)
            .skill("skills/s")
            .skill_file("skills/s", "references/x.md")
            .skill_file("skills/s", "references/y.md")
            .build();
        assert_eq!(run(&OrphanFile, &m, "").len(), 2);
    }
}
