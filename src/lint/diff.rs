//! Diff-aware lint: the steering model at a base commit, and the matching of its items to the
//! current ones.
//!
//! `aptitude lint --base <ref>` builds the model twice:
//! once from the working tree, once from `<ref>` extracted with `git archive` into a temp
//! directory (the working tree is never touched). Diff rules read the pair through
//! [`crate::lint::Ctx::base`] and [`match_items`].
//!
//! Items are matched per source path: by item id first, then by section path (headings with
//! their step numbers stripped) plus similar text, then by similar text alone.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context};

use crate::steering::{Item, ItemKind, SteeringConfig, SteeringModel};

/// A base commit's tree, extracted into a temp directory (deleted on drop).
#[derive(Debug)]
pub struct BaseTree {
    _dir: tempfile::TempDir,
    /// The project root inside the extracted tree (the same sub-path as the live root has
    /// below its git top level).
    pub root: PathBuf,
    /// The commit extracted.
    pub sha: String,
}

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().context("failed to run git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Extract commit `rev` of the git repo containing `root` into a temp directory, with
/// `git archive | tar -x`. Nothing in the working tree, index or refs changes.
pub fn materialize(root: &Path, rev: &str) -> anyhow::Result<BaseTree> {
    let sha = git(root, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])
        .with_context(|| format!("`{rev}` is not a commit in this repo"))?;
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    let top = top.canonicalize().unwrap_or(top);
    let live = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let prefix = live.strip_prefix(&top).map(Path::to_path_buf).unwrap_or_default();
    let dir = tempfile::Builder::new().prefix("aptitude-base-").tempdir()?;

    let mut archive = Command::new("git")
        .arg("-C")
        .arg(&top)
        .args(["archive", "--format=tar", &sha])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git archive")?;
    let stdout = archive.stdout.take().context("git archive: no stdout")?;
    let tar = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(dir.path())
        .stdin(stdout)
        .output()
        .context("failed to run tar")?;
    let status = archive.wait()?;
    if !status.success() || !tar.status.success() {
        bail!("could not extract {sha}: {}", String::from_utf8_lossy(&tar.stderr).trim());
    }
    let base_root = dir.path().join(&prefix);
    let base_root = base_root.canonicalize().unwrap_or(base_root);
    Ok(BaseTree { _dir: dir, root: base_root, sha })
}

/// Extract `rev` and build its steering model with `cfg`.
pub fn build_base(root: &Path, rev: &str, cfg: &SteeringConfig) -> anyhow::Result<(BaseTree, SteeringModel)> {
    let tree = materialize(root, rev)?;
    if !tree.root.is_dir() {
        // The project did not exist at the base: an empty model.
        let model = SteeringModel { version: SteeringModel::VERSION, root: tree.root.clone(), sources: vec![], items: vec![] };
        return Ok((tree, model));
    }
    let model = crate::steering::build(&tree.root, cfg)?;
    Ok((tree, model))
}

/// The commit changes are measured against (`aptitude run --changed`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Base {
    /// What was asked for or detected (`origin/HEAD`, `main`, a sha, ...).
    pub name: String,
    /// The merge-base of `name` and `HEAD`.
    pub sha: String,
}

/// Refs tried, in order, when no base is named.
pub const DEFAULT_BASES: &[&str] = &["origin/HEAD", "main", "master", "origin/main", "origin/master"];

/// The merge-base of `explicit` (or the first of [`DEFAULT_BASES`] that exists) with `HEAD`.
pub fn detect_base(repo: &Path, explicit: Option<&str>) -> anyhow::Result<Base> {
    let merge_base = |name: &str| -> anyhow::Result<Base> {
        git(repo, &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])?;
        let sha = git(repo, &["merge-base", name, "HEAD"])?;
        Ok(Base { name: name.to_string(), sha })
    };
    match explicit.filter(|s| !s.is_empty()) {
        Some(name) => merge_base(name).with_context(|| format!("--changed={name}: not a commit in this repo")),
        None => DEFAULT_BASES.iter().find_map(|b| merge_base(b).ok()).with_context(|| {
            format!("no base to compare with: none of {} exists. Pass --changed=<base>", DEFAULT_BASES.join(", "))
        }),
    }
}

/// Files changed since `base` (committed, staged, unstaged and untracked), relative to
/// `root`; files outside `root` are dropped.
pub fn changed_files(root: &Path, base: &str) -> anyhow::Result<Vec<PathBuf>> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    let top = top.canonicalize().unwrap_or(top);
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut out = Vec::new();
    let diff = git(&top, &["diff", "--name-only", "-z", base])?;
    let untracked = git(&top, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for f in diff.split('\0').chain(untracked.split('\0')).filter(|f| !f.is_empty()) {
        if let Ok(rel) = top.join(f).strip_prefix(&root) {
            let rel = rel.to_path_buf();
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Items of a base and a current model, paired up.
#[derive(Debug, Default)]
pub struct ItemDiff<'a> {
    /// `(base, current)` pairs, in current-model order.
    pub matched: Vec<(&'a Item, &'a Item)>,
    /// Base items with no current counterpart.
    pub removed: Vec<&'a Item>,
    /// Current items with no base counterpart.
    pub added: Vec<&'a Item>,
}

impl<'a> ItemDiff<'a> {
    /// Matched pairs whose text changed.
    pub fn changed(&self) -> impl Iterator<Item = &(&'a Item, &'a Item)> {
        self.matched.iter().filter(|(b, h)| b.text != h.text)
    }

    /// Ids of current items that are new or whose text changed.
    pub fn touched_ids(&self) -> HashSet<&'a str> {
        let mut out: HashSet<&str> = self.added.iter().map(|i| i.id.as_str()).collect();
        out.extend(self.changed().map(|(_, h)| h.id.as_str()));
        out
    }
}

/// Minimum word similarity for two items in the same (normalized) section to be the same item.
pub const SAME_SECTION_SIM: f64 = 0.5;
/// Minimum word similarity for two items in different sections to be the same item.
pub const ANY_SECTION_SIM: f64 = 0.7;

/// Pair the items of `base` and `head`, source by source (same path).
pub fn match_items<'a>(base: &'a SteeringModel, head: &'a SteeringModel) -> ItemDiff<'a> {
    let mut out = ItemDiff::default();
    let by_source = |m: &'a SteeringModel| {
        let mut map: BTreeMap<&'a Path, Vec<&'a Item>> = BTreeMap::new();
        for i in &m.items {
            map.entry(i.source.as_path()).or_default().push(i);
        }
        map
    };
    let b_src = by_source(base);
    let h_src = by_source(head);
    for (path, b_items) in &b_src {
        if !h_src.contains_key(path) {
            out.removed.extend(b_items.iter().copied());
        }
    }
    for (path, h_items) in &h_src {
        let Some(b_items) = b_src.get(path) else {
            out.added.extend(h_items.iter().copied());
            continue;
        };
        let (m, r, a) = match_source(b_items, h_items);
        out.matched.extend(m);
        out.removed.extend(r);
        out.added.extend(a);
    }
    out
}

#[allow(clippy::type_complexity)]
fn match_source<'a>(b: &[&'a Item], h: &[&'a Item]) -> (Vec<(&'a Item, &'a Item)>, Vec<&'a Item>, Vec<&'a Item>) {
    let mut b_used = vec![false; b.len()];
    let mut h_of: Vec<Option<usize>> = vec![None; h.len()];
    // 1. Same id.
    for (hi, hit) in h.iter().enumerate() {
        if let Some(bi) = b.iter().position(|x| x.id == hit.id) {
            if !b_used[bi] {
                b_used[bi] = true;
                h_of[hi] = Some(bi);
            }
        }
    }
    // 2./3. Similar text, same normalized section first; greedy by similarity.
    let words_b: Vec<BTreeSet<String>> = b.iter().map(|i| word_set(&i.text)).collect();
    let words_h: Vec<BTreeSet<String>> = h.iter().map(|i| word_set(&i.text)).collect();
    for same_section in [true, false] {
        let mut cands: Vec<(f64, usize, usize)> = Vec::new();
        for (hi, hit) in h.iter().enumerate() {
            if h_of[hi].is_some() {
                continue;
            }
            for (bi, bit) in b.iter().enumerate() {
                if b_used[bi] || bit.kind != hit.kind {
                    continue;
                }
                let sec = norm_section(&bit.section) == norm_section(&hit.section);
                if same_section && !sec {
                    continue;
                }
                let sim = if hit.kind == ItemKind::Heading && norm_title(&bit.text) == norm_title(&hit.text) {
                    1.0
                } else {
                    jaccard(&words_b[bi], &words_h[hi])
                };
                let min = if same_section { SAME_SECTION_SIM } else { ANY_SECTION_SIM };
                if sim >= min {
                    cands.push((sim, bi, hi));
                }
            }
        }
        cands.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap_or(std::cmp::Ordering::Equal).then((x.1, x.2).cmp(&(y.1, y.2))));
        for (_, bi, hi) in cands {
            if !b_used[bi] && h_of[hi].is_none() {
                b_used[bi] = true;
                h_of[hi] = Some(bi);
            }
        }
    }
    let mut matched = Vec::new();
    let mut added = Vec::new();
    for (hi, m) in h_of.iter().enumerate() {
        match m {
            Some(bi) => matched.push((b[*bi], h[hi])),
            None => added.push(h[hi]),
        }
    }
    let removed = b.iter().zip(&b_used).filter(|(_, u)| !**u).map(|(i, _)| *i).collect();
    (matched, removed, added)
}

/// Lowercase alphanumeric words of `text` (apostrophes kept inside words).
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let inner_apos = (c == '\'' || c == '’')
            && !cur.is_empty()
            && chars.get(i + 1).is_some_and(|n| n.is_alphanumeric());
        if c.is_alphanumeric() || inner_apos {
            if c == '’' { cur.push('\''); } else { cur.extend(c.to_lowercase()); }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The set of [`words`] of `text`.
pub fn word_set(text: &str) -> BTreeSet<String> {
    words(text).into_iter().collect()
}

/// Jaccard similarity of two word sets (0 when both are empty).
pub fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

/// A heading's title without `#`s, step numbering (`1.`, `2)`, `Step 3:`) or case.
pub fn norm_title(text: &str) -> String {
    let t = text.lines().next().unwrap_or("").trim().trim_start_matches('#').trim();
    strip_number(t).to_lowercase()
}

/// `t` without a leading step number (`1.`, `2)`, `Step 3:`, `3 -`).
pub fn strip_number(t: &str) -> &str {
    let t = t.trim();
    let lower = t.to_ascii_lowercase();
    let t = if lower.starts_with("step ") { &t[5..] } else { t };
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return t;
    }
    let rest = &t[digits..];
    match rest.chars().next() {
        Some('.') | Some(')') | Some(':') => rest[1..].trim_start(),
        Some(' ') if digits <= 2 && rest.trim_start().starts_with(['-', '–']) => {
            rest.trim_start().trim_start_matches(['-', '–']).trim_start()
        }
        _ => t,
    }
}

/// Section path with step numbers and case removed, for matching across renumbering.
pub fn norm_section(section: &[String]) -> Vec<String> {
    section.iter().map(|s| strip_number(s).to_lowercase()).collect()
}

/// The step number a heading title or list item starts with (`### 2. Decide`, `3) Run`).
pub fn step_number(text: &str) -> Option<u32> {
    let t = text.lines().next().unwrap_or("").trim().trim_start_matches('#').trim();
    let t = t.strip_prefix("Step ").or_else(|| t.strip_prefix("step ")).unwrap_or(t);
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 3 {
        return None;
    }
    let rest = &t[digits.len()..];
    if rest.starts_with('.') || rest.starts_with(')') || rest.starts_with(':') {
        digits.parse().ok()
    } else {
        None
    }
}

/// Common English words skipped when comparing content (`content_words`).
pub const STOPWORDS: &[&str] = &[
    "a", "about", "above", "after", "again", "all", "also", "an", "and", "any", "are", "as", "at", "be",
    "because", "been", "before", "being", "below", "between", "both", "but", "by", "can", "could", "did",
    "do", "does", "doing", "don't", "down", "during", "each", "else", "every", "few", "for", "from",
    "further", "get", "gets", "had", "has", "have", "having", "he", "her", "here", "hers", "him", "his",
    "how", "i", "if", "in", "into", "is", "it", "it's", "its", "itself", "just", "like", "may", "me",
    "might", "more", "most", "much", "must", "my", "no", "nor", "not", "now", "of", "off", "on", "once",
    "one", "only", "or", "other", "our", "ours", "out", "over", "own", "same", "she", "should", "so",
    "some", "such", "than", "that", "the", "their", "theirs", "them", "then", "there", "these", "they",
    "this", "those", "through", "to", "too", "under", "until", "up", "us", "use", "used", "uses", "using",
    "very", "via", "was", "we", "were", "what", "when", "where", "which", "while", "who", "whom", "why",
    "will", "with", "within", "without", "would", "you", "your", "yours", "yourself", "user", "users",
    "user's", "skill", "skills", "asks", "ask", "wants", "want",
];

/// Words of `text` that carry content: not a stopword, at least 3 characters, not a number.
pub fn content_words(text: &str) -> Vec<String> {
    words(text)
        .into_iter()
        .filter(|w| w.chars().count() >= 3 && !STOPWORDS.contains(&w.as_str()) && !w.chars().all(|c| c.is_ascii_digit()))
        .collect()
}

/// A source's text without its YAML frontmatter, and the byte offset where the body starts.
pub fn body_of(text: &str) -> (&str, usize) {
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            let after = 4 + end + 4;
            let after = text[after.min(text.len())..].find('\n').map(|n| after + n + 1).unwrap_or(text.len());
            return (&text[after.min(text.len())..], after.min(text.len()));
        }
    }
    (text, 0)
}

/// The skill's frontmatter `description`, if any.
pub fn description(model: &SteeringModel, skill_md: &Path) -> Option<String> {
    model
        .source(skill_md)?
        .frontmatter
        .as_ref()?
        .get("description")?
        .as_str()
        .map(str::to_string)
}

/// The 1-based line of the `description:` key in a file's frontmatter (1 if not found).
pub fn description_line(text: &str) -> u32 {
    text.lines().position(|l| l.starts_with("description:")).map(|n| n as u32 + 1).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::rules::testutil::write;

    #[test]
    fn titles_and_steps() {
        assert_eq!(norm_title("### 3. Register it"), "register it");
        assert_eq!(norm_title("## Step 2: Decide"), "decide");
        assert_eq!(strip_number("10) Go"), "Go");
        assert_eq!(strip_number("2024 plans"), "2024 plans");
        assert_eq!(step_number("### 2. Decide"), Some(2));
        assert_eq!(step_number("2024 plans"), None);
        assert_eq!(words("What's for dinner? `unparsed`"), ["what's", "for", "dinner", "unparsed"]);
        assert_eq!(body_of("---\na: 1\n---\n# T\n"), ("# T\n", 13));
    }

    #[test]
    fn matches_by_id_section_and_text() {
        let b = tempfile::tempdir().unwrap();
        let h = tempfile::tempdir().unwrap();
        write(b.path(), "CLAUDE.md", "# T\n\n## 1. First\n\nalpha beta gamma delta epsilon.\n\n## 2. Second\n\nkeep this line as it is.\n\ngone item here completely.\n");
        write(h.path(), "CLAUDE.md", "# T\n\n## 2. First\n\nalpha beta gamma delta zeta.\n\n## 1. Second\n\nkeep this line as it is.\n\nbrand new words appear.\n");
        let bm = crate::steering::build(b.path(), &Default::default()).unwrap();
        let hm = crate::steering::build(h.path(), &Default::default()).unwrap();
        let d = match_items(&bm, &hm);
        let texts = |v: &[&Item]| v.iter().map(|i| i.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&d.removed), ["gone item here completely."]);
        assert_eq!(texts(&d.added), ["brand new words appear."]);
        // Renumbered headings and the edited paragraph under one are matched.
        assert_eq!(d.matched.len(), 5, "{:?}", d.matched.iter().map(|(a, b)| (&a.text, &b.text)).collect::<Vec<_>>());
        assert_eq!(d.changed().count(), 3);
    }

    #[test]
    fn materializes_a_commit_without_touching_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        let sh = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(r).args(args).output().unwrap();
            assert!(ok.status.success(), "{args:?}: {}", String::from_utf8_lossy(&ok.stderr));
        };
        sh(&["init", "-q"]);
        sh(&["config", "user.email", "t@example.invalid"]);
        sh(&["config", "user.name", "t"]);
        write(r, "sub/CLAUDE.md", "old\n");
        sh(&["add", "-A"]);
        sh(&["commit", "-qm", "one"]);
        write(r, "sub/CLAUDE.md", "new\n");
        let t = materialize(&r.join("sub"), "HEAD").unwrap();
        assert_eq!(std::fs::read_to_string(t.root.join("CLAUDE.md")).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(r.join("sub/CLAUDE.md")).unwrap(), "new\n");
        assert!(materialize(r, "nope").is_err());
    }
}
