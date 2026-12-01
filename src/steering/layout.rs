//! Layout maps: paths written relative to a parent the text has already named.
//!
//! Two shapes are recognized:
//!
//! - **Nested bullet lists** whose items lead with a directory span:
//!   ```text
//!   - `plugin/app/`: the plugin.
//!     - `store/` the seam: `fs-store.ts`, `memory-store.ts` (tests).
//!   ```
//!   `store/` means `plugin/app/store/`, and `fs-store.ts` means `plugin/app/store/fs-store.ts`.
//! - **Drawn trees** (`├──`, `└──`, `│`) in a code block or paragraph, under a root line
//!   (`src/`, `.`) or directly at the source's directory or the repo root.
//!
//! A ref resolved this way gets the joined repo-relative path as its value. It is
//! [`Resolved::Exists`] when the joined path exists, and [`Resolved::Missing`] only when it
//! does not while its parent directory does (and the parent was named by a leading directory
//! span or a tree, not just mentioned in passing). Anything else keeps the plain resolution.

use std::path::{Path, PathBuf};

use super::load::rel_str;
use super::markdown::{indent, list_marker, Block, Fence};
use super::model::{Item, ItemKind, Ref, RefKind, Resolved};
use super::refs::{
    final_segment, has_known_ext, inline_spans, is_placeholder, is_placeholder_name,
    is_script_path, join_rel, Resolver, SourceCtx, KNOWN_NAMES,
};

/// Directory names that are build output or dependencies: never Missing.
const GENERATED: &[&str] = &[
    "node_modules", "dist", "build", "target", "out", "coverage", ".next", "__pycache__", "venv", ".venv",
];

/// True if `text` draws a tree.
/// Rewrite the refs of `items` (parallel to `blocks`) using layout context.
pub(crate) fn apply(blocks: &[Block], items: &mut [Item], resolver: &Resolver, src: &SourceCtx) {
    let mut stack: Vec<(usize, Option<PathBuf>)> = Vec::new();
    for (b, item) in blocks.iter().zip(items.iter_mut()) {
        if b.kind != ItemKind::Bullet {
            stack.clear();
            let drawn = is_drawn_tree(&item.text);
            if (b.kind == ItemKind::Code || (b.kind == ItemKind::Paragraph && drawn)) && is_tree(&item.text) {
                tree(b, item, resolver, src);
            }
            continue;
        }
        let first = &b.lines[0].text;
        let ind = indent(first);
        while stack.last().is_some_and(|(i, _)| *i >= ind) {
            stack.pop();
        }
        let ancestors: Vec<PathBuf> = stack.iter().rev().filter_map(|(_, a)| a.clone()).collect();
        let content_at = list_marker(first).unwrap_or(ind);
        let content: String = first.chars().skip(content_at).collect();
        let lead = leading_dir(&content);
        let own = lead.as_deref().and_then(|d| resolve_dir(d, &ancestors, resolver, src));
        stack.push((ind, own.clone()));
        bullet(item, lead.as_deref(), own.as_deref(), &ancestors, resolver, src);
    }
}

/// The directory span an item's text starts with (`` `core/` ``), if any.
fn leading_dir(content: &str) -> Option<String> {
    if !content.starts_with('`') {
        return None;
    }
    let span = inline_spans(content).into_iter().next()?;
    let span = span.trim();
    let ok = span.ends_with('/')
        && span.len() > 1
        && !span.starts_with(['/', '~', '$'])
        && !span.contains(char::is_whitespace)
        && !is_placeholder(span);
    ok.then(|| span.to_string())
}

/// Plain bases a source resolves a relative path against: its directory, its skill's
/// directory, and (outside skills) the repo root.
fn plain_bases(src: &SourceCtx) -> Vec<PathBuf> {
    let mut out = vec![src.path.parent().map(Path::to_path_buf).unwrap_or_default()];
    if let Some(sd) = src.skill_dir {
        out.push(sd.to_path_buf());
    } else {
        out.push(PathBuf::new());
    }
    out.dedup();
    out
}

/// Where a leading directory span points: under the nearest ancestor that has it, else
/// where it plainly exists, else under the nearest ancestor (so its children can be checked
/// against a directory that does not exist, which never makes them Missing).
fn resolve_dir(d: &str, ancestors: &[PathBuf], resolver: &Resolver, src: &SourceCtx) -> Option<PathBuf> {
    let is_dir = |p: &Path| resolver.root().join(p).is_dir();
    for a in ancestors {
        if let Some(p) = join_rel(a, d).filter(|p| is_dir(p)) {
            return Some(p);
        }
    }
    for b in plain_bases(src) {
        if let Some(p) = join_rel(&b, d).filter(|p| is_dir(p)) {
            return Some(p);
        }
    }
    ancestors.first().and_then(|a| join_rel(a, d))
}

/// A ref value that a layout may resolve: relative, concrete, not just an extension.
fn layout_candidate(r: &Ref) -> bool {
    let v = r.value.as_str();
    matches!(r.kind, RefKind::Path | RefKind::Script)
        && r.qualifier.is_none()
        && !v.is_empty()
        && !v.starts_with(['/', '~', '.', '@', '-'])
        && !is_placeholder(v)
}

fn filelike(v: &str) -> bool {
    has_known_ext(v) || v.ends_with('/') || KNOWN_NAMES.contains(&final_segment(v))
}

/// A joined path as a ref value: repo-relative, or skill-relative inside a skill (a skill's
/// paths are relative to its folder once installed).
fn display(p: &Path, dir: bool, src: &SourceCtx) -> String {
    let p = src.skill_dir.and_then(|sd| p.strip_prefix(sd).ok()).unwrap_or(p);
    let s = rel_str(p);
    if dir && !s.is_empty() {
        format!("{s}/")
    } else {
        s
    }
}

fn bullet(
    item: &mut Item,
    lead: Option<&str>,
    own: Option<&Path>,
    ancestors: &[PathBuf],
    resolver: &Resolver,
    src: &SourceCtx,
) {
    let exists = |p: &Path| resolver.exists(p);
    // Anchors (may be Missing-checked): own leading dir, then ancestors, nearest first.
    let anchors: Vec<PathBuf> = own.into_iter().map(Path::to_path_buf).chain(ancestors.iter().cloned()).collect();
    // Directories mentioned earlier in this item (Exists-only bases).
    let mut mentioned: Vec<PathBuf> = Vec::new();
    let mut lead_done = false;
    for r in item.refs.iter_mut() {
        if !layout_candidate(r) {
            continue;
        }
        let v = r.value.clone();
        let is_dir = v.ends_with('/');
        if !lead_done && Some(v.as_str()) == lead {
            lead_done = true;
            // A plainly resolved lead keeps its value; a nested one gets the joined path.
            if r.resolved != Resolved::Exists {
                if let Some(p) = own.filter(|p| exists(p)) {
                    r.value = display(p, true, src);
                    r.resolved = Resolved::Exists;
                }
            }
            continue;
        }
        let mut bases: Vec<PathBuf> = mentioned.iter().rev().cloned().collect();
        bases.extend(anchors.iter().cloned());
        let hit = bases.iter().find_map(|b| join_rel(b, &v).filter(|p| exists(p)));
        if r.resolved == Resolved::Exists {
            // Never second-guess a plain resolution; remember a directory as a base.
            if is_dir {
                let plain = plain_bases(src).into_iter().find_map(|b| join_rel(&b, &v).filter(|p| exists(p)));
                mentioned.extend(hit.or(plain));
            }
            continue;
        }
        if let Some(p) = hit {
            r.value = display(&p, is_dir, src);
            r.resolved = Resolved::Exists;
            if is_dir {
                mentioned.push(p);
            }
            continue;
        }
        // Missing only against the nearest anchor, when its directory exists.
        let Some(primary) = anchors.first().and_then(|a| join_rel(a, &v)) else { continue };
        let parent_ok = primary.parent().is_some_and(|p| resolver.root().join(p).is_dir());
        if parent_ok
            && filelike(&v)
            && !is_placeholder_name(&v)
            && !GENERATED.contains(&final_segment(&v))
            && !resolver.git_ignored(&rel_str(&primary))
        {
            r.value = display(&primary, is_dir, src);
            r.resolved = Resolved::Missing;
        }
    }
}

/// One entry of a drawn tree.
struct Entry {
    line: u32,
    in_fence: bool,
    col: usize,
    name: String,
}

fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '@' | '+'))
        && !name.contains("..")
        && !name.starts_with("//")
}

/// Where a drawn-tree line's entry name starts (after `├── `, `└── `, `|-- `), if the line
/// is one.
fn glyph_at(text: &str) -> Option<usize> {
    let (a, name_at) = text
        .find("── ")
        .map(|a| (a, a + "── ".len()))
        .or_else(|| text.find("-- ").map(|a| (a, a + 3)))?;
    text[..a]
        .chars()
        .all(|c| matches!(c, '│' | '├' | '└' | '|' | '`' | '+' | ' ' | '\t' | '\u{a0}'))
        .then_some(name_at)
}

/// The first whitespace-separated token of `s`, without trailing punctuation.
fn first_token(s: &str) -> &str {
    s.split_whitespace().next().unwrap_or("").trim_end_matches([',', ';', ':'])
}

/// Content lines of `text` (fence delimiters dropped).
fn content_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|l| {
        let t = l.trim_start();
        !t.starts_with("```") && !t.starts_with("~~~")
    })
}

/// An indented tree without glyphs: a first line that is a single directory (`src/`), then
/// at least two deeper lines whose first word is a file or directory name.
fn is_indent_tree(text: &str) -> bool {
    let mut lines = content_lines(text).filter(|l| !l.trim().is_empty());
    let Some(first) = lines.next() else { return false };
    let root = first.trim();
    let root_ok = indent(first) <= 3
        && (root == "." || (root.ends_with('/') && name_ok(root) && !root.contains(char::is_whitespace)));
    if !root_ok {
        return false;
    }
    let base = indent(first);
    lines
        .filter(|l| indent(l) > base && name_ok(first_token(l)) && filelike(first_token(l)))
        .take(2)
        .count()
        == 2
}

/// Box-drawing characters that never follow an entry name in a directory tree: a line
/// with one after its first glyph is a diagram or a dependency graph.
const DIAGRAM: &[char] = &['─', '┬', '┼', '┤', '┐', '┘', '┌', '►', '◄', '▶', '◀'];

/// A drawn tree: at least two `├── name` lines, and no line drawing past its name.
fn is_drawn_tree(text: &str) -> bool {
    let mut n = 0;
    for l in content_lines(text) {
        match glyph_at(l) {
            Some(at) if l[at..].contains(DIAGRAM) => return false,
            Some(_) => n += 1,
            None if l.contains(DIAGRAM) => return false,
            None => {}
        }
    }
    n >= 2
}

/// True if `text` is a layout tree: drawn (`├──`) or indented under a directory line.
pub(crate) fn is_tree(text: &str) -> bool {
    is_drawn_tree(text) || is_indent_tree(text)
}

fn tree_entries(b: &Block) -> Vec<Entry> {
    let text = b.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
    let drawn = is_drawn_tree(&text);
    let mut out = Vec::new();
    for l in &b.lines {
        if l.fence == Fence::Delim {
            continue;
        }
        let text = &l.text;
        let in_fence = matches!(l.fence, Fence::Inside(_));
        let (col, rest) = match glyph_at(text) {
            Some(name_at) if drawn => (text[..name_at].chars().count(), &text[name_at..]),
            _ => {
                let t = text.trim_start();
                if t.is_empty() || (drawn && !out.is_empty()) {
                    continue;
                }
                (text.chars().count() - t.chars().count(), t)
            }
        };
        let name = first_token(rest);
        // Indented trees also carry descriptions and their wrapped lines: only names that
        // look like files or directories are entries.
        let ok = name_ok(name) && (drawn || out.is_empty() || filelike(name));
        // A skipped line (comment, ellipsis, description) keeps its column, so lines below it
        // do not attach to the wrong parent.
        out.push(Entry { line: l.no, in_fence, col, name: if ok { name.to_string() } else { String::new() } });
    }
    out
}

fn tree(b: &Block, item: &mut Item, resolver: &Resolver, src: &SourceCtx) {
    let entries = tree_entries(b);
    let Some(first) = entries.first() else { return };
    let exists = |p: &Path| resolver.exists(p);
    let is_dir = |p: &Path| resolver.root().join(p).is_dir();
    // Root line (no glyph, shallowest column) or a forest at the source dir / repo root.
    let has_root = entries.len() > 1 && entries[1..].iter().all(|e| e.col > first.col);
    let base: PathBuf = if has_root {
        let n = first.name.trim_end_matches('/');
        if n.is_empty() && first.name != "./" && first.name != "." {
            return; // not a tree root (a diagram, a comment)
        }
        if n == "." || n.is_empty() {
            plain_bases(src).into_iter().find(|p| is_dir(p) || p.as_os_str().is_empty()).unwrap_or_default()
        } else {
            let repo_name = resolver.root().file_name().map(|f| f.to_string_lossy().to_string());
            if repo_name.as_deref() == Some(n) && src.skill_dir.is_none() {
                PathBuf::new()
            } else {
                match plain_bases(src).iter().find_map(|b| join_rel(b, n).filter(|p| is_dir(p))) {
                    Some(p) => p,
                    None => return, // a tree of some other project
                }
            }
        }
    } else {
        // Pick the base under which most top-level entries exist (at least half).
        let top_col = entries.iter().map(|e| e.col).min().unwrap_or(0);
        let tops: Vec<&Entry> = entries.iter().filter(|e| e.col == top_col && !e.name.is_empty()).collect();
        let score = |base: &Path| tops.iter().filter(|e| join_rel(base, &e.name).is_some_and(|p| exists(&p))).count();
        let best = plain_bases(src).into_iter().max_by_key(|b| score(b));
        match best {
            Some(b) if !tops.is_empty() && score(&b) * 2 >= tops.len() && score(&b) > 0 => b,
            _ => return,
        }
    };
    // stack of (col, path, exists)
    let mut stack: Vec<(usize, PathBuf, bool)> = Vec::new();
    let start = usize::from(has_root);
    if has_root {
        stack.push((first.col, base.clone(), true));
    }
    let mut new_refs = Vec::new();
    for e in &entries[start..] {
        while stack.last().is_some_and(|(c, _, _)| *c >= e.col) {
            stack.pop();
        }
        if e.name.is_empty() {
            stack.push((e.col, PathBuf::from("\0"), false));
            continue;
        }
        let (parent, parent_ok) = match stack.last() {
            Some((_, p, ok)) => (p.clone(), *ok),
            None => (base.clone(), true),
        };
        if parent.as_os_str() == "\0" {
            stack.push((e.col, PathBuf::from("\0"), false));
            continue;
        }
        let Some(path) = join_rel(&parent, &e.name) else {
            stack.push((e.col, PathBuf::from("\0"), false));
            continue;
        };
        let dir = e.name.ends_with('/');
        let found = exists(&path);
        let missing = !found
            && parent_ok
            && is_dir(&parent)
            && !is_placeholder(&e.name)
            && !is_placeholder_name(&e.name)
            && !GENERATED.contains(&final_segment(&e.name))
            && !resolver.git_ignored(&rel_str(&path));
        let value = display(&path, dir, src);
        let kind = if is_script_path(&value) { RefKind::Script } else { RefKind::Path };
        let resolved = if found {
            Resolved::Exists
        } else if missing {
            Resolved::Missing
        } else {
            Resolved::Unknown
        };
        new_refs.push(Resolver::mk(kind, &value, e.line, e.in_fence, None, resolved));
        // A file has no children: a deeper line under it is a wrapped description.
        let file = !dir && has_known_ext(&e.name);
        stack.push((e.col, if file { PathBuf::from("\0") } else { path }, found));
    }
    for r in new_refs {
        if !item.refs.iter().any(|x| x.line == r.line && x.value == r.value) {
            item.refs.push(r);
        }
    }
    item.refs.sort_by_key(|r| r.line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steering::{build, SteeringConfig};

    fn write(root: &Path, rel: &str, s: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn refs(root: &Path, file: &str) -> Vec<(u32, String, Resolved)> {
        let m = build(root, &SteeringConfig::default()).unwrap();
        m.items
            .iter()
            .filter(|i| i.source == Path::new(file))
            .flat_map(|i| i.refs.iter())
            .filter(|r| matches!(r.kind, RefKind::Path | RefKind::Script))
            .map(|r| (r.line, r.value.clone(), r.resolved))
            .collect()
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for f in ["plugin/app/core/result.ts", "plugin/app/store/fs-store.ts", "plugin/app/hooks/hooks.json", "plugin/app/vendor/VENDOR.json", "plugin/app/cli.ts"] {
            write(d.path(), f, "x");
        }
        d
    }

    #[test]
    fn nested_bullets_resolve_against_parent() {
        let d = repo();
        write(
            d.path(),
            "CLAUDE.md",
            "# Layout\n\n- `plugin/app/`: the plugin.\n  - `core/` rules: `result.ts`, `gone.ts`.\n  - `store/` seam: `fs-store.ts`, `memory-store.ts`, `hooks/hooks.json`.\n  - top level: `cli.ts`; `vendor/`: `VENDOR.json`.\n  - `nowhere/` x: `a.ts`.\n- `docs/`: `elsewhere.ts`\n",
        );
        let got = refs(d.path(), "CLAUDE.md");
        let want = |l: u32, v: &str, r: Resolved| (l, v.to_string(), r);
        for w in [
            want(3, "plugin/app/", Resolved::Exists),
            want(4, "plugin/app/core/", Resolved::Exists),
            want(4, "plugin/app/core/result.ts", Resolved::Exists),
            want(4, "plugin/app/core/gone.ts", Resolved::Missing),
            want(5, "plugin/app/store/fs-store.ts", Resolved::Exists),
            want(5, "plugin/app/store/memory-store.ts", Resolved::Missing),
            want(5, "plugin/app/hooks/hooks.json", Resolved::Exists),
            want(6, "plugin/app/cli.ts", Resolved::Exists),
            want(6, "plugin/app/vendor/VENDOR.json", Resolved::Exists),
        ] {
            assert!(got.contains(&w), "missing {w:?} in {got:?}");
        }
        // A parent that does not exist never makes children Missing; nor does a top-level
        // item whose leading dir does not exist.
        assert!(got.contains(&want(7, "a.ts", Resolved::Unknown)), "{got:?}");
        assert!(got.contains(&want(8, "elsewhere.ts", Resolved::Unknown)), "{got:?}");
    }

    #[test]
    fn skill_values_stay_skill_relative() {
        let d = repo();
        write(d.path(), "skills/s/scripts/test/a.test.mjs", "x");
        write(d.path(), "skills/s/scripts/run.mjs", "x");
        write(
            d.path(),
            "skills/s/SKILL.md",
            "---\nname: s\ndescription: d\n---\n- `scripts/`: helpers\n  - `test/` (`a.test.mjs`, `gone.test.mjs`)\n  - `run.mjs`\n",
        );
        let got = refs(d.path(), "skills/s/SKILL.md");
        let want = |l: u32, v: &str, r: Resolved| (l, v.to_string(), r);
        assert_eq!(
            got,
            vec![
                want(5, "scripts/", Resolved::Exists),
                want(6, "scripts/test/", Resolved::Exists),
                want(6, "scripts/test/a.test.mjs", Resolved::Exists),
                want(6, "scripts/test/gone.test.mjs", Resolved::Missing),
                want(7, "scripts/run.mjs", Resolved::Exists),
            ]
        );
    }

    #[test]
    fn drawn_tree_resolves_entries() {
        let d = repo();
        write(
            d.path(),
            "CLAUDE.md",
            "# Tree\n\n```\nplugin/app/\n├── core/\n│   ├── result.ts      # the Result\n│   └── old.ts\n├── store/\n│   └── memory-store.ts\n├── ...\n└── cli.ts\n```\n\n```\nmy-other-project/\n└── src/x.ts\n```\n",
        );
        let got = refs(d.path(), "CLAUDE.md");
        let want = |l: u32, v: &str, r: Resolved| (l, v.to_string(), r);
        assert_eq!(
            got,
            vec![
                want(5, "plugin/app/core/", Resolved::Exists),
                want(6, "plugin/app/core/result.ts", Resolved::Exists),
                want(7, "plugin/app/core/old.ts", Resolved::Missing),
                want(8, "plugin/app/store/", Resolved::Exists),
                want(9, "plugin/app/store/memory-store.ts", Resolved::Missing),
                want(11, "plugin/app/cli.ts", Resolved::Exists),
            ]
        );
    }

    #[test]
    fn deeper_line_under_a_file_is_a_description() {
        let d = repo();
        write(d.path(), "CLAUDE.md", "```\nplugin/app/\n  cli.ts           entry; also see\n                   core.ts for the rest\n  core/\n    result.ts\n```\n");
        let got = refs(d.path(), "CLAUDE.md");
        let values: Vec<&str> = got.iter().map(|r| r.1.as_str()).collect();
        assert_eq!(values, ["plugin/app/cli.ts", "plugin/app/core/", "plugin/app/core/result.ts"]);
    }

    #[test]
    fn indented_tree_without_glyphs() {
        let d = repo();
        write(
            d.path(),
            "CLAUDE.md",
            "```\nplugin/app/\n  core/            pure rules\n    result.ts        the one Result<T>; see api.ts\n                     wrapped description line\n    gone.ts          removed\n  store/\n    fs-store.ts      host\n```\n\n```\nnpm test\n  --watch\n```\n",
        );
        let got = refs(d.path(), "CLAUDE.md");
        let want = |l: u32, v: &str, r: Resolved| (l, v.to_string(), r);
        assert_eq!(
            got,
            vec![
                want(3, "plugin/app/core/", Resolved::Exists),
                want(4, "plugin/app/core/result.ts", Resolved::Exists),
                want(6, "plugin/app/core/gone.ts", Resolved::Missing),
                want(7, "plugin/app/store/", Resolved::Exists),
                want(8, "plugin/app/store/fs-store.ts", Resolved::Exists),
            ]
        );
        assert!(is_tree("```\nsrc/\n  a.ts  x\n  b/\n```"));
        assert!(!is_tree("```\nnpm test\n  --watch\n```"));
        assert!(!is_tree("┌──────┐\n└──────┘"));
        assert!(!is_tree("```\nsdk ──┬── state ──── api\n       ├── api\n       └── stream ──┬── x\n```"));
        assert!(is_tree("```\nsrc/\n├── a.ts   # → the entry\n└── b/\n```"));
    }

    #[test]
    fn rootless_tree_needs_most_tops_to_exist() {
        let d = repo();
        write(d.path(), "CLAUDE.md", "```\n├── plugin/\n│   └── app/\n│       └── nope.ts\n└── README.md\n```\n\n```\n├── src/\n└── lib/\n```\n");
        let got = refs(d.path(), "CLAUDE.md");
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[2], (4, "plugin/app/nope.ts".to_string(), Resolved::Missing));
        assert_eq!(got[3], (5, "README.md".to_string(), Resolved::Missing));
    }
}
