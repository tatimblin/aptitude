//! `misplaced`: an always-loaded item that is only about one folder.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use super::{strip_prefixes, SUGGESTED};
use crate::lint::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use crate::steering::{ItemKind, Load, RefKind, Resolved};

const NAME: &str = "misplaced";

/// A bullet or paragraph in an always-loaded source whose existing, unqualified path refs
/// (at least two distinct ones) all sit in one top-level directory `D`. Suggests moving it to
/// `D/CLAUDE.md`, which loads only when the agent works in `D`. Dot-directories are skipped.
///
/// Missing or unresolved paths in other folders (placeholders, globs) also count against a
/// single folder. Items whose existing paths are all documents or directories (a "read
/// `docs/a.md` and `docs/b.md`" pointer) are skipped: a pointer only works if it is loaded
/// before the agent goes there.
pub struct Misplaced;

impl Rule for Misplaced {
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
        "An always-loaded item whose paths all sit in one folder; it could load only there"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let model = ctx.model;
        let mut out = Vec::new();
        for item in &model.items {
            if !matches!(item.kind, ItemKind::Bullet | ItemKind::Paragraph) {
                continue;
            }
            let Some(src) = model.source(&item.source) else {
                continue;
            };
            if src.load != Load::Always {
                continue;
            }
            let paths: BTreeSet<&str> = item
                .refs
                .iter()
                .filter(|r| r.kind == RefKind::Path && r.resolved == Resolved::Exists)
                .filter(|r| r.qualifier.is_none())
                .map(|r| strip_prefixes(&r.value).trim_end_matches('/'))
                .collect();
            if paths.len() < 2 || paths.iter().all(|p| is_doc(ctx.root, p)) {
                continue;
            }
            // Paths that are missing or unresolved (placeholders like `crates/x/{a,b}.rs`)
            // still show the item is about their folder too.
            let others = item
                .refs
                .iter()
                .filter(|r| r.kind == RefKind::Path && r.resolved != Resolved::Exists)
                .filter(|r| r.qualifier.is_none())
                .filter_map(|r| top_dir(strip_prefixes(&r.value).trim_end_matches('/')))
                .chain(span_dirs(ctx.root, &item.text))
                .map(Some);
            let tops: BTreeSet<Option<String>> =
                paths.iter().map(|p| top_dir(p)).chain(others).collect();
            let tops: Vec<Option<String>> = tops.into_iter().collect();
            let [Some(d)] = tops.as_slice() else { continue };
            let d = d.as_str();
            if d.starts_with('.') || !ctx.root.join(d).is_dir() || src.path.starts_with(d) {
                continue;
            }
            let to = PathBuf::from(d).join("CLAUDE.md");
            let mut msg = ctx.diag(
                NAME,
                Layer::Opinion,
                &item.source,
                item.lines.0,
                format!("only refers to {d}/; move it to {}", to.display()),
            );
            msg.item_id = Some(item.id.clone());
            msg.evidence = paths.iter().map(|p| format!("refers to {p}")).collect();
            msg.fixes.push(Edit::Move {
                item: item.id.clone(),
                to,
            });
            out.push(msg);
        }
        out
    }
}

/// Top directories (existing in the repo) of slash paths written in inline code spans, even
/// ones the parser does not take as refs (`crates/x/{a,b}.rs`).
fn span_dirs(root: &Path, text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter(|s| !s.contains(char::is_whitespace))
        .filter_map(|s| top_dir(strip_prefixes(s).trim_end_matches('/')))
        .filter(|d| !d.starts_with('.') && root.join(d).is_dir())
        .collect()
}

/// True if repo-relative `p` is a directory or a prose document (`.md`, `.mdx`, `.txt`).
fn is_doc(root: &Path, p: &str) -> bool {
    let ext = Path::new(p)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    matches!(ext.as_deref(), Some("md" | "mdx" | "txt")) || root.join(p).is_dir()
}

/// First component of a relative path with at least two components.
fn top_dir(p: &str) -> Option<String> {
    let mut comps = Path::new(p).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(d)), Some(_)) => Some(d.to_string_lossy().to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::SourceKind;

    fn bullet(paths: &[(&str, Resolved)]) -> (tempfile::TempDir, crate::steering::SteeringModel) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("db/migrations")).unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        let refs = paths
            .iter()
            .map(|(p, r)| rf(RefKind::Path, p, 7, *r))
            .collect();
        let m = ModelBuilder::new(&root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                7,
                "- Migrations go in ... and are run by ...",
                refs,
            )
            .build();
        (dir, m)
    }

    #[test]
    fn all_in_one_dir_suggests_move() {
        let (_dir, m) = bullet(&[
            ("db/migrations/", Resolved::Exists),
            ("db/migrate.sh", Resolved::Exists),
            ("db/old.sql", Resolved::Missing),
        ]);
        let d = run(&Misplaced, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].message, "only refers to db/; move it to db/CLAUDE.md");
        assert_eq!(
            d[0].fixes,
            vec![Edit::Move {
                item: d[0].item_id.clone().unwrap(),
                to: "db/CLAUDE.md".into()
            }]
        );
    }

    #[test]
    fn mixed_dirs_single_ref_or_top_level_files_not_reported() {
        for refs in [
            &[
                ("db/a.sql", Resolved::Exists),
                ("web/x.ts", Resolved::Exists),
            ][..],
            &[("db/a.sql", Resolved::Exists)][..],
            &[
                ("db/a.sql", Resolved::Exists),
                ("Makefile", Resolved::Exists),
            ][..],
            &[("nope/a", Resolved::Exists), ("nope/b", Resolved::Exists)][..],
            // A pointer to docs is read from anywhere.
            &[
                ("db/README.md", Resolved::Exists),
                ("db/migrations/", Resolved::Exists),
            ][..],
            // A placeholder path in another folder.
            &[
                ("db/a.sql", Resolved::Exists),
                ("db/b.sql", Resolved::Exists),
                ("web/gen/{a,b}.ts", Resolved::Unknown),
            ][..],
        ] {
            let (_dir, m) = bullet(refs);
            assert!(run(&Misplaced, &m, "").is_empty(), "{refs:?}");
        }
    }

    #[test]
    fn unparsed_span_path_in_another_dir_blocks() {
        let (dir, _) = bullet(&[]);
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                3,
                "- Generated: `db/a.sql`, `db/b.sql`, `web/gen/{a,b}.ts`",
                vec![
                    rf(RefKind::Path, "db/a.sql", 3, Resolved::Exists),
                    rf(RefKind::Path, "db/b.sql", 3, Resolved::Exists),
                ],
            )
            .build();
        assert!(run(&Misplaced, &m, "").is_empty());
    }
}
