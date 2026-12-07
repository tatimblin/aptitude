//! [`TextStore`]: the steering docs attribution matches against, in every version sessions
//! saw, each mapped onto the working tree's lines.
//!
//! A doc's working-tree text is its base version. A session that saw other text (logged:
//! a load's content, an injected SKILL.md body, a `Read` result; else a git blob with the
//! logged hash; else the file as of the newest commit before the session, see
//! [`super::versions`]) gets a version of its own, matched as that text and placed through a
//! line diff: an unchanged line lands on its current line, a changed or deleted one is
//! [`Place::Removed`], and a version with no known text is [`Place::Older`].

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::paths::Refs;
use super::versions::{line_map, skill_version, History, Via};
use crate::profile::session::{skill_body, text_hash};
use crate::steering::markdown::LineIndex;
use crate::steering::shell::Ask;
use crate::steering::{SkillDir, SourceKind, SteeringModel};

/// Which version of a doc a [`Doc`] is.
#[derive(Debug, Clone)]
pub enum Version {
    /// The working tree's.
    Current,
    /// Another version: per line (0-based), the current line it is unchanged as.
    Mapped {
        to_current: Vec<Option<u32>>,
        /// 1-based lines the text covers (a ranged read covers a slice).
        known: std::ops::RangeInclusive<u32>,
        via: Via,
    },
    /// Another version whose text is unknown.
    Unknown,
}

/// Where line `l` of a [`Doc`] lands in the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A current line, and how its version was known (`None`: the working tree's).
    Line(u32, Option<Via>),
    /// A changed or deleted line: `(current line, text)` of its nearest enclosing heading
    /// that survives, and the old line, trimmed.
    Removed { heading: Option<(u32, String)>, text: String, via: Via },
    /// A version with unknown text.
    Older,
}

/// What a session that has one version of a doc holds of it: what `profile` charges its
/// tokens for ([`TextStore::held`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// The working tree's text.
    Current,
    /// A version whose text is unknown: charged as the working tree's.
    Unknown,
    /// Another version: the current lines it has unchanged (the lines before a slice it
    /// says nothing of included), and its lines changed or removed since, as `(current line
    /// of the nearest surviving enclosing heading, the old line trimmed)`.
    Mapped { lines: BTreeSet<u32>, removed: Vec<(Option<u32>, String)> },
}

impl Held {
    /// Whether current line `l` is in the text held.
    pub fn has(&self, l: u32) -> bool {
        match self {
            Held::Current | Held::Unknown => true,
            Held::Mapped { lines, .. } => lines.contains(&l),
        }
    }
}

/// One steering doc (one version of it).
#[derive(Debug, Clone)]
pub struct Doc {
    /// Its key: the repo-relative path (`profile`), or `<skill dir>/<file>` (run evidence).
    pub key: String,
    /// Index of the working tree's version of this doc.
    pub base: usize,
    pub version: Version,
    /// [`text_hash`] of the working-tree text (for a SKILL.md: of its body).
    pub hash: u64,
    pub kind: SourceKind,
    pub tokens: u32,
    /// The owning skill's directory (repo-relative for `profile`).
    pub skill_dir: Option<PathBuf>,
    /// For a SKILL.md: the files of its skill, relative to the skill dir (`scripts/x.py`).
    pub skill_files: Vec<String>,
    /// The lines, classified (empty if unreadable).
    pub idx: LineIndex,
    /// The `needs-approval` constructs of its shell blocks ([`crate::steering::shell::doc_asks`]).
    pub asks: Vec<(usize, Ask)>,
    /// Its `path`/`script` refs.
    pub refs: Refs,
    /// `(git work dir, path in it)`: where its history is.
    git: (PathBuf, String),
}

/// What a new [`Doc`] is: everything but its text.
pub struct DocSpec {
    pub key: String,
    pub kind: SourceKind,
    pub tokens: u32,
    pub skill_dir: Option<PathBuf>,
    /// `(git work dir, path in it)`.
    pub git: (PathBuf, String),
}

/// Re-deriving a version's refs: the repo and its resolver (`profile` only).
struct RefsCx {
    root: PathBuf,
    resolver: crate::steering::refs::Resolver,
}

/// The docs, in every version seen (see the module docs).
#[derive(Default)]
pub struct TextStore {
    /// The working tree's docs, then other versions as sessions show them.
    pub docs: Vec<Doc>,
    /// Key → index of the working tree's version.
    by_key: HashMap<String, usize>,
    /// `(base, text hash, first line)` → index of that version (cached across sessions).
    variants: HashMap<(usize, u64, u32), usize>,
    /// Base → its unknown version.
    unknown: HashMap<usize, usize>,
    histories: HashMap<PathBuf, History>,
    refs: Option<RefsCx>,
}

impl TextStore {
    /// An empty store whose versions have no refs (run evidence).
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty store whose versions' refs resolve in the repo at `root` (`profile`).
    pub fn with_refs(root: &Path, resolver: crate::steering::refs::Resolver) -> Self {
        TextStore { refs: Some(RefsCx { root: root.to_path_buf(), resolver }), ..Self::default() }
    }

    /// The steering of the repo at `root`: `model`'s sources but those `skip` drops, with
    /// their refs, each skill's files on its SKILL.md, and git history at `root`.
    pub fn steering(root: &Path, model: &SteeringModel, skills: &[SkillDir], skip: impl Fn(&Path) -> bool) -> Self {
        let resolver = crate::steering::refs::Resolver::new(
            root,
            skills.iter().map(|d| d.name.clone()).collect(),
            skills.iter().map(|d| d.dir.clone()).collect(),
        );
        let mut store = TextStore::with_refs(root, resolver);
        for s in model.sources.iter().filter(|s| !skip(&s.path)) {
            let skill_dir = skills.iter().find(|d| s.path.starts_with(&d.dir)).map(|d| d.dir.clone());
            let text = std::fs::read_to_string(root.join(&s.path)).unwrap_or_default();
            let items: Vec<&crate::steering::Item> = model.items.iter().filter(|i| i.source == s.path).collect();
            let refs = Refs::of(root, &s.path, skill_dir.as_deref(), &items);
            let key = s.path.to_string_lossy().into_owned();
            let git = (root.to_path_buf(), key.clone());
            store.add(DocSpec { key, kind: s.kind, tokens: s.tokens, skill_dir, git }, &text, refs);
        }
        // Skill files, relative to the skill dir, on each skill's SKILL.md.
        let all: Vec<(String, Option<PathBuf>)> = store.docs.iter().map(|d| (d.key.clone(), d.skill_dir.clone())).collect();
        for d in store.docs.iter_mut().filter(|d| d.kind == SourceKind::Skill) {
            let Some(sd) = d.skill_dir.clone() else { continue };
            d.skill_files = all
                .iter()
                .filter(|(_, dir)| dir.as_ref() == Some(&sd))
                .filter_map(|(k, _)| Path::new(k).strip_prefix(&sd).ok().map(|p| p.to_string_lossy().into_owned()))
                .filter(|r| r != "SKILL.md")
                .collect();
        }
        store
    }

    /// Add the working tree's version of a doc: `text`, with `refs`. Returns its index.
    pub fn add(&mut self, spec: DocSpec, text: &str, refs: Refs) -> usize {
        let i = self.docs.len();
        let hash = if spec.kind == SourceKind::Skill { text_hash(skill_body(text)) } else { text_hash(text) };
        self.by_key.insert(spec.key.clone(), i);
        self.docs.push(Doc {
            key: spec.key,
            base: i,
            version: Version::Current,
            hash,
            kind: spec.kind,
            tokens: spec.tokens,
            skill_dir: spec.skill_dir,
            skill_files: Vec::new(),
            idx: LineIndex::markdown(text),
            asks: crate::steering::shell::doc_asks(text),
            refs,
            git: spec.git,
        });
        i
    }

    /// The working tree's version of the doc with key `key`.
    pub fn by_key(&self, key: &str) -> Option<usize> {
        self.by_key.get(key).copied()
    }

    /// The indices of the working tree's versions.
    pub fn bases(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.docs.len()).filter(|&i| self.docs[i].base == i)
    }

    fn history(&mut self, base: usize) -> (&mut History, String) {
        let (dir, path) = self.docs[base].git.clone();
        let h = self.histories.entry(dir.clone()).or_insert_with(|| History::new(&dir));
        (h, path)
    }

    /// The version of doc `base` whose text (from line `start`) is `text`.
    fn variant(&mut self, base: usize, text: &str, start: u32, via: Via) -> usize {
        let start = start.max(1);
        let key = (base, text_hash(text), start);
        if let Some(&i) = self.variants.get(&key) {
            return i;
        }
        // Lines before a slice are blank: they hold nothing to match.
        let full = format!("{}{text}", "\n".repeat(start as usize - 1));
        let b = &self.docs[base];
        let rel = PathBuf::from(&b.key);
        let refs = match &mut self.refs {
            Some(cx) => {
                let items = if rel.extension().is_some_and(|e| e.eq_ignore_ascii_case("md")) {
                    let doc = crate::steering::markdown::parse(&full);
                    crate::steering::load::items_for(&rel, &doc, &mut cx.resolver, b.skill_dir.as_deref(), 4.0)
                } else {
                    Vec::new()
                };
                let item_refs: Vec<&crate::steering::Item> = items.iter().collect();
                Refs::of(&cx.root, &rel, b.skill_dir.as_deref(), &item_refs)
            }
            None => Refs::default(),
        };
        let old: Vec<&str> = text.lines().collect();
        let cur: Vec<&str> = b.idx.lines.iter().map(String::as_str).collect();
        let mut to_current = vec![None; start as usize - 1];
        to_current.extend(line_map(&old, &cur));
        let known = start..=(start + old.len() as u32).saturating_sub(1);
        let doc = Doc {
            key: b.key.clone(),
            base,
            version: Version::Mapped { to_current, known, via },
            hash: b.hash,
            kind: b.kind,
            tokens: b.tokens,
            skill_dir: b.skill_dir.clone(),
            skill_files: b.skill_files.clone(),
            idx: LineIndex::markdown(&full),
            asks: crate::steering::shell::doc_asks(&full),
            refs,
            git: b.git.clone(),
        };
        self.docs.push(doc);
        self.variants.insert(key, self.docs.len() - 1);
        self.docs.len() - 1
    }

    /// The version of `base` with unknown text: matched as the working tree's, placed under
    /// the file.
    fn unknown(&mut self, base: usize) -> usize {
        if let Some(&i) = self.unknown.get(&base) {
            return i;
        }
        let mut doc = self.docs[base].clone();
        doc.version = Version::Unknown;
        self.docs.push(doc);
        self.unknown.insert(base, self.docs.len() - 1);
        self.docs.len() - 1
    }

    /// The hash of `text` as [`Doc::hash`] of `base` is taken (SKILL.md: of its body).
    fn hash_as(&self, base: usize, text: &str) -> u64 {
        if self.docs[base].kind == SourceKind::Skill {
            text_hash(skill_body(text))
        } else {
            text_hash(text)
        }
    }

    /// The version of `base` a session logged with content hash `hash` (`texts`: the
    /// session's logged texts by hash): the working tree's when equal, else from the logged
    /// text, else from a commit with that hash, else unknown. A logged SKILL.md is its body
    /// (no frontmatter): its lines are numbered as in the commit whose body it is, when
    /// there is one, else after the working tree's frontmatter, so an old line number reads
    /// as a line of the file.
    pub fn logged(&mut self, base: usize, hash: u64, texts: &HashMap<u64, String>) -> usize {
        if self.docs[base].hash == hash {
            return base;
        }
        let skill = self.docs[base].kind == SourceKind::Skill;
        let hash_of = move |t: &str| if skill { text_hash(skill_body(t)) } else { text_hash(t) };
        if let Some(t) = texts.get(&hash) {
            if !skill {
                return self.variant(base, t, 1, Via::Logged);
            }
            let current = self.docs[base].idx.lines.join("\n");
            let (h, path) = self.history(base);
            let (text, start) = skill_version(h, &path, hash, t, &current);
            return self.variant(base, &text, start, Via::Logged);
        }
        let (h, path) = self.history(base);
        match h.with_hash(&path, hash, hash_of) {
            Some(t) => self.variant(base, &t, 1, Via::GitHash),
            None => self.unknown(base),
        }
    }

    /// The version of `base` a successful Read showed (`text` from line `start`), given the
    /// version `known` the session already had: that one when the text agrees with it (a
    /// slice says nothing of the rest), else the working tree's when it agrees, else the
    /// text's own.
    pub fn read_version(&mut self, base: usize, known: Option<usize>, start: u32, text: &str) -> usize {
        let off = start.max(1) as usize - 1;
        let agrees = |v: usize| {
            let doc = &self.docs[v];
            !matches!(doc.version, Version::Unknown)
                && text.lines().enumerate().all(|(k, l)| doc.idx.lines.get(off + k).is_some_and(|c| c.trim_end() == l.trim_end()))
        };
        if let Some(v) = known.filter(|&v| agrees(v)) {
            return v;
        }
        if agrees(base) {
            return base;
        }
        self.variant(base, text, start, Via::Logged)
    }

    /// The version of `base` a session that began at `start` (epoch seconds) saw without
    /// logging a copy of it: the working tree's when the file (`file`) was last modified
    /// before then (or nothing tells otherwise), else the file at the newest commit before
    /// then (`git-time`).
    pub fn untold(&mut self, base: usize, start: i64, file: &Path) -> usize {
        let mtime = std::fs::metadata(file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        if mtime.is_none_or(|m| m <= start) {
            return base;
        }
        let (h, path) = self.history(base);
        match h.at(&path, start) {
            Some(t) if self.hash_as(base, &t) != self.docs[base].hash => self.variant(base, &t, 1, Via::GitTime),
            _ => base,
        }
    }

    /// Where line `l` (1-based) of version `a` lands in the working tree.
    pub fn place(&self, a: usize, l: u32) -> Place {
        let doc = &self.docs[a];
        match &doc.version {
            Version::Current => Place::Line(l, None),
            Version::Unknown => Place::Older,
            Version::Mapped { to_current, known, via } => {
                if !known.contains(&l) {
                    return Place::Older;
                }
                let at = |x: u32| to_current.get(x as usize - 1).copied().flatten();
                match at(l) {
                    Some(c) => Place::Line(c, Some(*via)),
                    None => {
                        let base = &self.docs[doc.base];
                        let heading = doc
                            .idx
                            .heading_path(l)
                            .iter()
                            .rev()
                            .filter(|&&(_, h)| h != l)
                            .find_map(|&(_, h)| at(h))
                            .map(|c| (c, base.idx.lines.get(c as usize - 1).map_or("", |t| t.trim()).to_string()));
                        let text = doc.idx.lines.get(l as usize - 1).map_or("", |t| t.trim()).to_string();
                        Place::Removed { heading, text, via: *via }
                    }
                }
            }
        }
    }

    /// What a session with version `a` holds of the doc ([`Held`]): the working tree's
    /// lines a line of `a` is unchanged as, and `a`'s lines changed or removed since. A line
    /// the working tree added is not held. A slice (a ranged read, a SKILL.md body) holds the
    /// lines before it as the working tree's: it says nothing of them.
    pub fn held(&self, a: usize) -> Held {
        let Version::Mapped { known, .. } = &self.docs[a].version else {
            return if matches!(self.docs[a].version, Version::Unknown) { Held::Unknown } else { Held::Current };
        };
        let mut lines: BTreeSet<u32> = (1..*known.start()).collect();
        let mut removed = Vec::new();
        for l in known.clone() {
            match self.place(a, l) {
                Place::Line(c, _) => {
                    lines.insert(c);
                }
                Place::Removed { heading, text, .. } if !text.is_empty() => removed.push((heading.map(|h| h.0), text)),
                _ => {}
            }
        }
        Held::Mapped { lines, removed }
    }

    /// Line `l` of version `a` in the working tree: `Some(current line)`, None when changed
    /// or removed since (or of a version with unknown text).
    pub fn current(&self, a: usize, l: u32) -> Option<u32> {
        match self.place(a, l) {
            Place::Line(c, _) => Some(c),
            _ => None,
        }
    }
}
