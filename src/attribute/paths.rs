//! Paths against steering lines: the `path`/`script` refs of a doc ([`Refs`]), a path
//! tool's target against them ([`path_match`]), the static edges of a skill without logs
//! ([`static_edges`]), and which lines of a file a read covers
//! ([`bash_reads`], [`line_range`]).
//!
//! A target path matches lines whose refs resolve to it: exactly 3, as a template 2
//! (placeholders such as `YYYY-MM-DD`, `<name>`, `{x}`, `*` match within one path segment).
//! A directory ref matches only the directory itself (a Glob or Grep of it), never files
//! under it, and never from a heading. Refs resolve against the source's directory, its
//! skill's directory and the repo root.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{unique_best, Line, Match};
use crate::command::Script;
use crate::steering::markdown::LineIndex;
use crate::steering::{RefKind, SkillDir, SteeringModel};

/// The `path`/`script` refs of one doc version.
#[derive(Debug, Clone, Default)]
pub struct Refs {
    /// `(line, repo-relative candidate paths)` of each ref.
    pub refs: Vec<(u32, Vec<String>)>,
    /// Per entry of `refs`: the candidates that are templates (`rules/YYYY-MM-DD.xml`,
    /// `scripts/<name>.py`), as anchored patterns.
    pub templates: Vec<Vec<regex::Regex>>,
    /// Per entry of `refs`: the ref names a directory (written with a trailing `/`, or one
    /// of its candidates is a directory in the repo).
    pub dir_ref: Vec<bool>,
}

impl Refs {
    /// The refs of `items` (of the doc at repo-relative `rel`, in skill dir `skill_dir`),
    /// resolved against the doc's directory, the skill's directory and the repo `root`.
    pub fn of(root: &Path, rel: &Path, skill_dir: Option<&Path>, items: &[&crate::steering::Item]) -> Refs {
        let mut out = Refs::default();
        for it in items {
            for r in it.refs.iter().filter(|r| matches!(r.kind, RefKind::Path | RefKind::Script)) {
                let v = r.value.trim_start_matches("./");
                let mut cands = Vec::new();
                let mut bases: Vec<PathBuf> = Vec::new();
                if r.qualifier.is_none() {
                    bases.push(rel.parent().map(Path::to_path_buf).unwrap_or_default());
                }
                if let Some(sd) = skill_dir {
                    bases.push(sd.to_path_buf());
                }
                if r.qualifier.is_none() {
                    bases.push(PathBuf::new());
                }
                for b in bases {
                    if let Some(p) = join_rel(&b, v) {
                        if !cands.contains(&p) {
                            cands.push(p);
                        }
                    }
                }
                if !cands.is_empty() {
                    let is_dir = r.value.ends_with('/') || cands.iter().any(|p| root.join(p).is_dir());
                    out.templates.push(cands.iter().filter_map(|p| template(p)).collect());
                    out.dir_ref.push(is_dir);
                    out.refs.push((r.line, cands));
                }
            }
        }
        out
    }
}

fn join_rel(base: &Path, rel: &str) -> Option<String> {
    let rel = rel.trim_end_matches('/');
    let rel = rel.split('#').next().unwrap_or(rel);
    if rel.is_empty() {
        return None;
    }
    let mut out: Vec<String> = base.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            p => out.push(p.to_string()),
        }
    }
    Some(out.join("/"))
}

/// A template path ref (`rules/proposed/YYYY-MM-DD.xml`, `scripts/<name>.py`, `a/{x}.md`,
/// `logs/*.json`) as an anchored pattern: each placeholder matches within one path segment
/// (`**` and `...` across segments). None for a literal path, or when the last segment has
/// no literal letter or digit left (`<file>` alone names nothing).
pub(crate) fn template(path: &str) -> Option<regex::Regex> {
    if !crate::steering::refs::is_placeholder(path) {
        return None;
    }
    let dated = path.contains("YYYY");
    let mut re = String::from("^");
    let mut last_literal = false;
    let mut i = 0;
    let b = path.as_bytes();
    while i < path.len() {
        let rest = &path[i..];
        let (pat, len): (&str, usize) = if rest.starts_with("**") {
            (".*", 2)
        } else if rest.starts_with("...") {
            (".*", 3)
        } else if rest.starts_with('…') {
            (".*", '…'.len_utf8())
        } else if rest.starts_with('*') {
            ("[^/]*", 1)
        } else if rest.starts_with('?') {
            ("[^/]", 1)
        } else if let Some(close) = ["<>", "{}", "[]"].iter().find_map(|p| {
            let (o, c) = (p.as_bytes()[0], p.as_bytes()[1]);
            (b[i] == o).then(|| rest.find(c as char)).flatten()
        }) {
            ("[^/]+", close + 1)
        } else if let Some(var) = rest.strip_prefix('$') {
            let n = var
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '{' || c == '}'))
                .map_or(rest.len(), |n| n + 1);
            ("[^/]+", n)
        } else if rest.starts_with("YYYY") {
            (r"\d{4}", 4)
        } else if dated && ["MM", "DD", "HH"].iter().any(|t| rest.starts_with(t)) {
            (r"\d{2}", 2)
        } else if rest.starts_with("Www") {
            (r"W\d{2}", 3)
        } else if rest.starts_with("XXX") {
            let n = rest.find(|c: char| c != 'X').unwrap_or(rest.len());
            ("[^/]+", n)
        } else {
            let c = rest.chars().next()?;
            if c == '/' {
                last_literal = false;
            } else if c.is_ascii_alphanumeric() {
                last_literal = true;
            }
            re.push_str(&regex::escape(&c.to_string()));
            i += c.len_utf8();
            continue;
        };
        re.push_str(pat);
        i += len;
    }
    re.push('$');
    if !last_literal {
        return None;
    }
    regex::Regex::new(&re).ok()
}

/// A path tool's target (`form`, repo-relative) against the refs of `docs` (`(doc index,
/// its lines, its refs)`): a ref naming exactly that path scores 3, a template ref matching
/// it 2. A directory ref matches only its own path (a Glob or Grep of that directory), never
/// the files under it, and never from a heading line.
pub fn path_match<'a>(docs: impl IntoIterator<Item = (usize, &'a LineIndex, &'a Refs)>, form: &str) -> Match<Line> {
    let mut cands = Vec::new();
    for (a, idx, refs) in docs {
        for (k, (line, paths)) in refs.refs.iter().enumerate() {
            if refs.dir_ref[k] && idx.is_heading(*line as usize - 1) {
                continue;
            }
            let score = if paths.iter().any(|p| p == form) {
                3
            } else if refs.templates[k].iter().any(|t| t.is_match(form)) {
                2
            } else {
                0
            };
            if score > 0 {
                cands.push((score, (a, *line)));
            }
        }
    }
    unique_best(cands)
}

/// For tied lines `tied` of doc `idx` (index `a`): the one tied line inside the section
/// (deepest enclosing heading) of line `hot`. None when that section holds none or several.
pub fn section_pick(idx: &LineIndex, a: usize, hot: u32, tied: &[Line]) -> Option<Line> {
    let &(level, head) = idx.heading_path(hot).last()?;
    let inside: Vec<Line> =
        tied.iter().copied().filter(|&(b, t)| b == a && idx.heading_path(t).contains(&(level, head))).collect();
    match inside[..] {
        [one] => Some(one),
        _ => None,
    }
}

/// For lines tied in one doc (`idx_of` gives each doc's lines): the line of the deepest
/// heading enclosing them all, if any. Lines in different docs have no common heading.
pub fn common_heading<'a>(idx_of: impl Fn(usize) -> &'a LineIndex, tied: &[Line]) -> Option<Line> {
    let (&(a, first), rest) = tied.split_first()?;
    if rest.iter().any(|&(b, _)| b != a) {
        return None;
    }
    let idx = idx_of(a);
    let mut common = idx.heading_path(first);
    for &(_, l) in rest {
        let p = idx.heading_path(l);
        let n = common.iter().zip(&p).take_while(|(x, y)| x == y).count();
        common.truncate(n);
    }
    common.last().map(|&(_, line)| (a, line))
}

/// The steering-relevant reads in a Bash command: `cat FILE...` (whole files), `head [-n N]
/// FILE...` (the first N lines, default 10), `sed -n 'A[,B]p' FILE...`. Each as `(path as
/// written, first line, line count or None for the rest)`. Commands inside `$(...)` and
/// `<(...)` count; backtick bodies do not.
pub fn bash_reads(cmd: &str) -> Vec<(String, u64, Option<u64>)> {
    let mut out = Vec::new();
    for simple in Script::parse(cmd).parts.iter().filter(|p| !p.in_backticks()) {
        let words: Vec<String> = simple
            .all_words()
            .map(|w| w.text.clone())
            .skip_while(|w| (w.contains('=') && !w.starts_with('-')) || w == "sudo")
            .collect();
        let Some(first) = words.first() else { continue };
        let args = &words[1..];
        match first.rsplit('/').next().unwrap_or(first) {
            "cat" => {
                for a in args.iter().filter(|a| !a.starts_with('-')) {
                    out.push((a.clone(), 1, None));
                }
            }
            "head" => {
                let mut n = 10u64;
                let mut files = Vec::new();
                let mut it = args.iter();
                while let Some(a) = it.next() {
                    if a == "-n" || a == "--lines" {
                        let Some(v) = it.next().and_then(|v| v.parse().ok()) else { return out };
                        n = v;
                    } else if let Some(v) = a.strip_prefix("--lines=").or_else(|| a.strip_prefix("-n")).or_else(|| a.strip_prefix('-')) {
                        match v.parse() {
                            Ok(v) => n = v,
                            Err(_) => return out, // -c (bytes), unknown flags: not a line range
                        }
                    } else {
                        files.push(a.clone());
                    }
                }
                out.extend(files.into_iter().map(|f| (f, 1, Some(n))));
            }
            "sed" => {
                static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                let re = RE.get_or_init(|| regex::Regex::new(r"^(\d+)(?:,(\d+|\$))?p$").unwrap());
                if args.first().map(String::as_str) != Some("-n") {
                    continue;
                }
                let Some(c) = args.get(1).and_then(|s| re.captures(s)) else { continue };
                let a: u64 = c[1].parse().unwrap_or(1).max(1);
                let count = match c.get(2).map(|m| m.as_str()) {
                    None => Some(1),
                    Some("$") => None,
                    Some(b) => Some(b.parse::<u64>().unwrap_or(a).saturating_sub(a) + 1),
                };
                for f in args[2..].iter().filter(|f| !f.starts_with('-')) {
                    out.push((f.clone(), a, count));
                }
            }
            _ => {}
        }
    }
    out
}

/// The 1-based line range from line `off` (1-based) for `lim` lines (`None`: to the end).
pub fn line_range(off: u64, lim: Option<u64>, len: usize) -> std::ops::RangeInclusive<u32> {
    let off = off.max(1);
    let lim = lim.unwrap_or(len as u64);
    let end = (off + lim).saturating_sub(1).min(len as u64);
    (off as u32)..=(end as u32)
}

/// Normalize a reference value against candidate bases; true if it names `target`.
fn ref_names(value: &str, bases: &[&Path], target: &Path) -> bool {
    let v = value.trim_start_matches("./").trim_end_matches('/');
    if v.is_empty() {
        return false;
    }
    let norm = |p: PathBuf| -> PathBuf {
        let mut out = PathBuf::new();
        for c in p.components() {
            match c {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                c => out.push(c),
            }
        }
        out
    };
    std::iter::once(PathBuf::from(v)).chain(bases.iter().map(|b| b.join(v))).any(|c| norm(c) == target)
}

/// Static edges (no session logs): each of skill `sd`'s `files` under the first reference line
/// naming it, as `file → (from file, line)` (SKILL.md first,
/// then the other files in path order).
pub fn static_edges(model: &SteeringModel, sd: &SkillDir, files: &[String]) -> BTreeMap<String, (String, u32)> {
    let md = sd.skill_md.to_string_lossy().into_owned();
    let mut froms = vec![md];
    froms.extend(files.iter().cloned());
    let mut out = BTreeMap::new();
    for to in files {
        let target = Path::new(to);
        'from: for from in &froms {
            if from == to {
                continue;
            }
            let from_dir = Path::new(from).parent().unwrap_or(Path::new(""));
            for it in model.items.iter().filter(|i| i.source == Path::new(from)) {
                for r in &it.refs {
                    if !matches!(r.kind, RefKind::Path | RefKind::Script) {
                        continue;
                    }
                    if ref_names(&r.value, &[sd.dir.as_path(), from_dir], target) {
                        out.insert(to.clone(), (from.clone(), r.line));
                        break 'from;
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_rel_and_ref_names_above_the_start() {
        assert_eq!(join_rel(Path::new("a"), "../x/").as_deref(), Some("x"));
        assert_eq!(join_rel(Path::new("a"), "..").as_deref(), Some(""));
        assert_eq!(join_rel(Path::new("a"), "/x#frag").as_deref(), Some("a/x"));
        assert_eq!(join_rel(Path::new("a"), "../../x"), None, "escapes the repo");
        // ref_names drops a `..` that climbs above the start.
        assert!(ref_names("../x", &[Path::new("a")], Path::new("x")));
        assert!(ref_names("../../x", &[], Path::new("x")));
        assert!(!ref_names("../y", &[Path::new("a")], Path::new("x")));
    }
}
