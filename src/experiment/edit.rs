//! Applying typed [`Edit`]s to steering text, and turning them into workspace
//! [`Transform`]s for experiment variants.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::lint::diagnostic::Edit;
use crate::steering::{Item, SteeringModel};
use crate::workspace::Transform;
use crate::yaml::{ContextEntry, TestOptions};

/// Apply a text edit to `text`, the full contents of `item`'s source file.
///
/// - `Remove` deletes the item's lines (1-based, inclusive). If that leaves
///   two blank lines meeting (or a blank line at the start or end of the
///   file), one is dropped.
/// - `Replace` swaps the item's lines for the edit's text.
/// - `Move` / `ToPermission` touch more than one file and are an error here.
///
/// Errors if the edit names a different item, the line range is outside the
/// file, or the lines no longer match `item.text` (stale model).
pub fn apply(text: &str, item: &Item, edit: &Edit) -> Result<String> {
    let edit_item = match edit {
        Edit::Remove { item } | Edit::Replace { item, .. } => item,
        Edit::Move { .. } | Edit::ToPermission { .. } => {
            bail!("not a text edit; apply via edit::plan")
        }
    };
    if edit_item != &item.id {
        bail!("edit is for item `{edit_item}`, not `{}`", item.id);
    }

    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (start, end) = item.lines;
    if start == 0 || start > end || end as usize > lines.len() {
        bail!(
            "item `{}` lines {start}-{end} are outside {} ({} lines)",
            item.id,
            item.source.display(),
            lines.len()
        );
    }
    let (s, e) = (start as usize - 1, end as usize);
    let current: Vec<&str> = lines[s..e].iter().map(|l| l.trim_end_matches(['\n', '\r'])).collect();
    if current.join("\n").trim_end() != item.text.replace("\r\n", "\n").trim_end() {
        bail!(
            "{} lines {start}-{end} no longer match item `{}`; rebuild the model",
            item.source.display(),
            item.id
        );
    }

    let before = &lines[..s];
    let after = &lines[e..];
    let mut out = String::with_capacity(text.len());
    match edit {
        Edit::Remove { .. } => {
            let is_blank = |l: &&str| l.trim().is_empty();
            let prev_blank_or_bof = before.last().is_none_or(is_blank);
            let next_blank = after.first().is_some_and(is_blank);
            let mut before = before;
            let mut after = after;
            if prev_blank_or_bof && next_blank {
                after = &after[1..];
            } else if after.is_empty() && before.last().is_some_and(is_blank) {
                before = &before[..before.len() - 1];
            }
            before.iter().for_each(|l| out.push_str(l));
            after.iter().for_each(|l| out.push_str(l));
        }
        Edit::Replace { text: new, .. } => {
            before.iter().for_each(|l| out.push_str(l));
            out.push_str(new);
            let replaced_ended_with_newline = lines[e - 1].ends_with('\n');
            if replaced_ended_with_newline && !new.is_empty() && !new.ends_with('\n') {
                out.push('\n');
            }
            after.iter().for_each(|l| out.push_str(l));
        }
        Edit::Move { .. } | Edit::ToPermission { .. } => unreachable!("rejected above"),
    }
    Ok(out)
}

/// Transforms that build the variant where `edit` is applied to item
/// `item_id`: the item's source file (read from `root`) with the edit applied,
/// written to `ws_rel_path` in the workspace (see [`workspace_path_for`]).
pub fn variant_transforms(
    model: &SteeringModel,
    root: &Path,
    item_id: &str,
    edit: &Edit,
    ws_rel_path: &Path,
) -> Result<Vec<Transform>> {
    let item = model
        .item(item_id)
        .with_context(|| format!("no item with id `{item_id}` in the steering model"))?;
    let src = root.join(&item.source);
    let text = std::fs::read_to_string(&src)
        .with_context(|| format!("Failed to read steering source {}", src.display()))?;
    let new_text = apply(&text, item, edit)?;
    Ok(vec![Transform::Replace(ws_rel_path.to_path_buf(), new_text)])
}

/// Where the repo file `repo_abs` lands in a test's workspace, relative to
/// the workspace root: through a `context[].from` entry (which takes
/// precedence, since it overwrites the fixture), through a fixture `context:`
/// entry whose `fixture/<path>` resolves to it (a symlink such as
/// `fixture/CLAUDE.md -> ../../../CLAUDE.md`, or a symlinked directory that
/// holds it; the same canonicalization coverage uses), or else as part of the
/// fixture copy. `None` if the file reaches the workspace none of these ways.
pub fn workspace_path_for(test: &TestOptions, test_dir: &Path, repo_abs: &Path) -> Option<PathBuf> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let target = canon(repo_abs);
    // Later `from:` entries overwrite earlier ones, so the last match wins.
    let from_match = test.context.iter().rev().find_map(|entry| match entry {
        ContextEntry::From { path, from } => {
            let rel = target.strip_prefix(canon(&test_dir.join(from))).ok()?;
            Some(if rel.as_os_str().is_empty() { path.clone() } else { path.join(rel) })
        }
        _ => None,
    });
    let fixture_dir = test.fixture.as_ref().map(|f| test_dir.join(f));
    let context_match = || {
        let fixture = fixture_dir.as_ref()?;
        test.context.iter().find_map(|entry| match entry {
            ContextEntry::Path(_) | ContextEntry::Replace { .. } => {
                let path = entry.path();
                let resolved = fixture.join(path).canonicalize().ok()?;
                let rel = target.strip_prefix(&resolved).ok()?;
                Some(if rel.as_os_str().is_empty() { path.to_path_buf() } else { path.join(rel) })
            }
            _ => None,
        })
    };
    from_match.or_else(context_match).or_else(|| {
        let fixture = canon(fixture_dir.as_ref()?);
        let rel = target.strip_prefix(&fixture).ok()?;
        (!rel.as_os_str().is_empty()).then(|| rel.to_path_buf())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steering::ItemKind;

    fn item(lines: (u32, u32), text: &str) -> Item {
        Item {
            id: "CLAUDE.md#x/00000000".into(),
            source: "CLAUDE.md".into(),
            lines,
            kind: ItemKind::Bullet,
            section: vec![],
            text: text.into(),
            tokens: 0,
            refs: vec![],
        }
    }

    fn remove() -> Edit {
        Edit::Remove { item: "CLAUDE.md#x/00000000".into() }
    }

    const DOC: &str = "# T\n\n- a\n- b\n- c\n\npara\n";

    #[test]
    fn remove_middle_first_last() {
        assert_eq!(apply(DOC, &item((4, 4), "- b"), &remove()).unwrap(), "# T\n\n- a\n- c\n\npara\n");
        // First line: the blank line it leaves at the top is dropped.
        assert_eq!(apply(DOC, &item((1, 1), "# T"), &remove()).unwrap(), "- a\n- b\n- c\n\npara\n");
        // Last line: the trailing blank line is dropped.
        assert_eq!(apply(DOC, &item((7, 7), "para"), &remove()).unwrap(), "# T\n\n- a\n- b\n- c\n");
    }

    #[test]
    fn remove_collapses_double_blank() {
        let doc = "a\n\nb\n\nc\n";
        assert_eq!(apply(doc, &item((3, 3), "b"), &remove()).unwrap(), "a\n\nc\n");
        // A multi-line block.
        assert_eq!(apply(DOC, &item((3, 5), "- a\n- b\n- c"), &remove()).unwrap(), "# T\n\npara\n");
    }

    #[test]
    fn replace_lines() {
        let e = Edit::Replace { item: "CLAUDE.md#x/00000000".into(), text: "- B1\n- B2".into() };
        assert_eq!(apply(DOC, &item((4, 4), "- b"), &e).unwrap(), "# T\n\n- a\n- B1\n- B2\n- c\n\npara\n");
        let e = Edit::Replace { item: "CLAUDE.md#x/00000000".into(), text: "- B\n".into() };
        assert_eq!(apply(DOC, &item((4, 4), "- b"), &e).unwrap(), "# T\n\n- a\n- B\n- c\n\npara\n");
    }

    #[test]
    fn apply_errors() {
        let mv = Edit::Move { item: "CLAUDE.md#x/00000000".into(), to: "db/CLAUDE.md".into() };
        assert!(apply(DOC, &item((4, 4), "- b"), &mv).unwrap_err().to_string().contains("edit::plan"));
        let tp = Edit::ToPermission { item: "CLAUDE.md#x/00000000".into(), pattern: "Bash(npm *)".into() };
        assert!(apply(DOC, &item((4, 4), "- b"), &tp).is_err());
        assert!(apply(DOC, &item((4, 4), "- b"), &Edit::Remove { item: "other".into() }).is_err());
        assert!(apply(DOC, &item((9, 9), "x"), &remove()).is_err());
        assert!(apply(DOC, &item((0, 1), "x"), &remove()).is_err());
        // Stale model: the lines changed.
        assert!(apply(DOC, &item((4, 4), "- something else"), &remove()).is_err());
    }

    #[test]
    fn variant_transforms_reads_source_from_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), DOC).unwrap();
        let model = SteeringModel {
            version: 1,
            root: dir.path().into(),
            sources: vec![],
            items: vec![item((4, 4), "- b")],
        };
        let ts = variant_transforms(&model, dir.path(), "CLAUDE.md#x/00000000", &remove(), Path::new(".claude/CLAUDE.md"))
            .unwrap();
        assert_eq!(ts, vec![Transform::Replace(".claude/CLAUDE.md".into(), "# T\n\n- a\n- c\n\npara\n".into())]);
        assert!(variant_transforms(&model, dir.path(), "nope", &remove(), Path::new("x")).is_err());
    }

    #[test]
    fn workspace_path_for_maps_from_and_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(r.join("skills/x")).unwrap();
        std::fs::write(r.join("skills/x/SKILL.md"), "s").unwrap();
        std::fs::write(r.join("AGENTS.md"), "a").unwrap();
        std::fs::create_dir_all(r.join("tests/a/fixture/sub")).unwrap();
        std::fs::write(r.join("tests/a/fixture/sub/CLAUDE.md"), "c").unwrap();
        let test_dir = r.join("tests/a");
        let opts = TestOptions::from_yaml(
            "fixture: fixture\ncontext:\n  - {path: .claude/skills/x, from: ../../skills/x}\n  - {path: CLAUDE.md, from: ../../AGENTS.md}\n",
        )
        .unwrap();

        assert_eq!(
            workspace_path_for(&opts, &test_dir, &r.join("skills/x/SKILL.md")),
            Some(PathBuf::from(".claude/skills/x/SKILL.md"))
        );
        assert_eq!(workspace_path_for(&opts, &test_dir, &r.join("AGENTS.md")), Some(PathBuf::from("CLAUDE.md")));
        assert_eq!(
            workspace_path_for(&opts, &test_dir, &r.join("tests/a/fixture/sub/CLAUDE.md")),
            Some(PathBuf::from("sub/CLAUDE.md"))
        );
        assert_eq!(workspace_path_for(&opts, &test_dir, &r.join("other.md")), None);
        assert_eq!(workspace_path_for(&TestOptions::default(), &test_dir, &r.join("AGENTS.md")), None);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_path_for_follows_symlinked_context_entries() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path().canonicalize().unwrap();
        std::fs::write(r.join("CLAUDE.md"), "c").unwrap();
        std::fs::create_dir_all(r.join("skills/x/refs")).unwrap();
        std::fs::write(r.join("skills/x/SKILL.md"), "s").unwrap();
        std::fs::write(r.join("skills/x/refs/a.md"), "a").unwrap();
        std::fs::create_dir_all(r.join("tests/a/fixture/.claude")).unwrap();
        std::os::unix::fs::symlink("../../../CLAUDE.md", r.join("tests/a/fixture/CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink("../../../../skills", r.join("tests/a/fixture/.claude/skills")).unwrap();
        let test_dir = r.join("tests/a");
        let opts = TestOptions::from_yaml("fixture: fixture
context: [CLAUDE.md, .claude/skills]
").unwrap();

        assert_eq!(workspace_path_for(&opts, &test_dir, &r.join("CLAUDE.md")), Some(PathBuf::from("CLAUDE.md")));
        assert_eq!(
            workspace_path_for(&opts, &test_dir, &r.join("skills/x/SKILL.md")),
            Some(PathBuf::from(".claude/skills/x/SKILL.md"))
        );
        assert_eq!(
            workspace_path_for(&opts, &test_dir, &r.join("skills/x/refs/a.md")),
            Some(PathBuf::from(".claude/skills/x/refs/a.md"))
        );
        // Without the context entry the symlink is not followed (coverage would not count it).
        let bare = TestOptions::from_yaml("fixture: fixture
context: [AGENTS.md]
").unwrap();
        assert_eq!(workspace_path_for(&bare, &test_dir, &r.join("CLAUDE.md")), None);
    }
}
