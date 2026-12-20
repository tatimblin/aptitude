//! Attribution: which steering line a tool call, a read or a skill-file open belongs to. One
//! answer, shared by run evidence ([`crate::evidence`], a denied call in one run) and
//! `profile` ([`crate::profile`], every call of every session).
//!
//! - [`command`]: a Bash command against doc lines (its simple commands, each on its unique
//!   best line, with basis, runners-up and ties);
//! - [`ask`]: the `needs-approval` finding that predicted a denial;
//! - [`paths`]: a path tool's target against the docs' `path`/`script` refs, and which
//!   lines a Bash read covers;
//! - [`shown`]: the skill files a Bash result shows in full, however the command named them;
//! - [`store`]: the docs in every version sessions saw ([`TextStore`]);
//! - [`versions`]: where a version's text comes from (logged text, git) and the line diff
//!   that maps it onto the working tree;
//! - [`Attributor`]: the operations over a store (a call, a path, an edge, the prediction),
//!   with [`InContext`], the docs a session has in context at a call.
//!
//! Facts only: a call lands on a line only when that line is the unique best match; a tie
//! lands nowhere ([`Match::Tie`]), never guessed.
//!
//! Which lines can match a call: those of the steering in context when the call was made
//! ([`InContext`]). For `profile`: files from the session's `loads` (at their attachment's
//! timestamp), a skill's `SKILL.md` after its `Skill` call, and a skill file after a read of
//! it that ran; for run evidence, the installed skills' docs the same way. Each in the
//! version the session saw ([`TextStore`]).
//!
//! Command lines are those inside a shell fence (`bash`, `sh`, `zsh`, `shell`, `console` or
//! unlabeled), outside heredoc bodies, plus inline code spans of two or more words outside
//! fences. YAML/JSON/other fences and heredoc bodies are data, in a doc and in a command.
//!
//! - **Bash.** [`command::prescribe`]: the command (heredoc bodies dropped) is split into
//!   its simple commands (parts); each lands on its own unique best line. One that mentions
//!   a script (a file of an in-context skill, or a `script`/`path` reference of an
//!   in-context line; run evidence: a file of an installed skill) matches the lines
//!   mentioning that script, command lines first, then inline code, then the rest, scored
//!   by subcommand 4, each shared `--flag` 1, same shape 1, then fewer flags the line has
//!   and the command lacks; flag values never count; a line continued with `\` is scored
//!   as one. A subcommand that no candidate shares matches nothing. Any other part matches
//!   command lines that run the same command word and subcommand, scored by shared flags.
//! - **Read / Edit / Write / NotebookEdit / Glob / Grep.** [`paths::path_match`] of the
//!   target path against the in-context refs.
//! - **Skill.** Skipped: an invocation, not an action a line prescribes.
//! - **Other tools.** Not considered.

pub mod ask;
pub mod command;
pub mod paths;
pub mod shown;
pub mod store;
pub mod versions;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub use command::{PartMatch, Prescription};
pub use store::{Doc, DocSpec, Place, TextStore, Version};
use crate::steering::markdown::LineIndex;
use crate::steering::shell::Ask;
use crate::steering::SourceKind;

/// A line of a doc: `(doc index, 1-based line)`.
pub type Line = (usize, u32);

/// Where something landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match<T> {
    /// Nothing matches.
    None,
    /// Two or more candidates tie for the best match.
    Tie(Vec<T>),
    /// The unique best candidate.
    One(T),
}

/// The unique best of `(score, candidate)` pairs.
pub fn unique_best<T: Ord + Clone>(mut cands: Vec<(u32, T)>) -> Match<T> {
    cands.sort();
    cands.dedup();
    let Some((best, one)) = cands.last().cloned() else { return Match::None };
    if cands.iter().filter(|c| c.0 == best).count() > 1 {
        Match::Tie(cands.into_iter().filter(|c| c.0 == best).map(|c| c.1).collect())
    } else {
        Match::One(one)
    }
}

/// Which docs a session has in context at a call, and in which version.
#[derive(Debug, Clone, Default)]
pub struct InContext {
    /// In-context docs: the index of the version the session has of each.
    pub active: Vec<usize>,
    /// Base doc index → the version this session has (absent: not yet known).
    pub view: HashMap<usize, usize>,
    /// Per skill dir: the most recent line a call was attributed to.
    pub hot: HashMap<PathBuf, Line>,
    /// The doc version a read of the session last showed (a skill file, SKILL.md, ...).
    pub last_read: Option<usize>,
}

impl InContext {
    /// Doc `v` is in context (where it was, else last).
    pub fn activate(&mut self, v: usize) {
        if !self.active.contains(&v) {
            self.active.push(v);
        }
    }

    /// Version `v` of doc `base` enters context now: any version of it leaves, and `v` comes
    /// last (run evidence's order).
    pub fn enter(&mut self, store: &TextStore, base: usize, v: usize) {
        self.active.retain(|&a| store.docs[a].base != base);
        self.active.push(v);
    }

    /// The session now has version `v` of doc `base` (in context or not).
    pub fn set_view(&mut self, store: &TextStore, base: usize, v: usize) {
        self.view.insert(base, v);
        for a in self.active.iter_mut() {
            if store.docs[*a].base == base {
                *a = v;
            }
        }
    }
}

/// Attribution over one [`TextStore`]: calls, paths, edges and the `needs-approval`
/// prediction, all as `(doc index, 1-based line)` of the store.
pub struct Attributor {
    pub store: TextStore,
    /// The script names every command is matched with (run evidence: the installed skills'
    /// files); `None`: the in-context docs' own (their skill's files and the files their
    /// refs name, in the repo at `root`).
    scripts: Option<Vec<String>>,
    root: PathBuf,
}

impl Attributor {
    /// Attribution with the in-context docs' own script names, in the repo at `root`.
    pub fn new(store: TextStore, root: &Path) -> Self {
        Attributor { store, scripts: None, root: root.to_path_buf() }
    }

    /// Attribution with a fixed list of script names.
    pub fn with_scripts(store: TextStore, scripts: Vec<String>) -> Self {
        Attributor { store, scripts: Some(scripts), root: PathBuf::new() }
    }

    /// Script names (`scripts/x.py`, `references/a.md`) that in-context steering knows and
    /// `cmd` mentions: files of in-context skills, and files of `script`/`path` refs.
    fn script_names(&self, active: &[usize], cmd: &str) -> Vec<String> {
        if let Some(s) = &self.scripts {
            return s.clone();
        }
        let mut names: Vec<String> = Vec::new();
        for &a in active {
            let doc = &self.store.docs[a];
            // Files the refs name (repo-relative), and the same relative to the skill dir.
            let files: Vec<&String> =
                doc.refs.refs.iter().flat_map(|(_, c)| c.iter()).filter(|p| self.root.join(p).is_file()).collect();
            let doc_dir = Path::new(&doc.key).parent().map(Path::to_path_buf).unwrap_or_default();
            let in_skill = files.iter().flat_map(|p| {
                [doc.skill_dir.as_deref(), Some(doc_dir.as_path())]
                    .into_iter()
                    .flatten()
                    .filter_map(|d| Path::new(p).strip_prefix(d).ok().map(|r| r.to_string_lossy().into_owned()))
                    .collect::<Vec<_>>()
            });
            let all: Vec<String> =
                doc.skill_files.iter().cloned().chain(in_skill).chain(files.iter().map(|p| (*p).clone())).collect();
            for n in all {
                if n.contains('/') && !names.contains(&n) && command::mentions_script(cmd, &n) {
                    names.push(n);
                }
            }
        }
        names
    }

    /// A Bash command against the `active` docs ([`command::prescribe`]): each part on its
    /// own unique best line; lines as store indices.
    pub fn bash(&self, active: &[usize], cmd: &str) -> Prescription {
        let names = self.script_names(active, cmd);
        let docs: Vec<&LineIndex> = active.iter().map(|&a| &self.store.docs[a].idx).collect();
        let mut p = command::prescribe(&docs, cmd, &names);
        let at = |(d, l): Line| (active[d], l);
        for part in &mut p.parts {
            part.found = match std::mem::replace(&mut part.found, Match::None) {
                Match::None => Match::None,
                Match::Tie(v) => Match::Tie(v.into_iter().map(at).collect()),
                Match::One(x) => Match::One(at(x)),
            };
            part.others = part.others.iter().map(|&x| at(x)).collect();
        }
        p
    }

    /// Version `v` of doc `base`, which a session logged with content hash `hash` (`texts`:
    /// its logged texts), enters context `cx` ([`TextStore::logged`]). Returns the version.
    pub fn load(&mut self, cx: &mut InContext, base: usize, hash: u64, texts: &HashMap<u64, String>) -> usize {
        let v = self.store.logged(base, hash, texts);
        cx.set_view(&self.store, base, v);
        cx.activate(v);
        v
    }

    /// The version of `base` the session of `cx` (begun at `start`, an ISO timestamp) has,
    /// found from git when it logged none ([`TextStore::untold`]).
    pub fn view_of(&mut self, cx: &mut InContext, base: usize, start: Option<&str>) -> usize {
        if let Some(&v) = cx.view.get(&base) {
            return v;
        }
        let v = match start.and_then(versions::epoch) {
            Some(start) => {
                let file = self.root.join(&self.store.docs[base].key);
                self.store.untold(base, start, &file)
            }
            None => base,
        };
        cx.view.insert(base, v);
        v
    }

    /// The version of `base` a successful Read showed: `shown` (`(first line, text)`) when
    /// the log has the text ([`TextStore::read_version`]), else [`Self::view_of`].
    pub fn read_view(&mut self, cx: &mut InContext, base: usize, shown: Option<(u32, &str)>, start: Option<&str>) -> usize {
        match shown {
            Some((first, text)) => {
                let v = self.store.read_version(base, cx.view.get(&base).copied(), first, text);
                cx.set_view(&self.store, base, v);
                v
            }
            None => self.view_of(cx, base, start),
        }
    }

    /// A path tool's target (`form`, repo-relative) against the refs of the `active` docs
    /// ([`paths::path_match`]).
    pub fn path(&self, active: &[usize], form: &str) -> Match<Line> {
        paths::path_match(active.iter().map(|&a| (a, &self.store.docs[a].idx, &self.store.docs[a].refs)), form)
    }

    /// Tool call `name` (`input`) against the `active` docs: a Bash command per
    /// [`Self::bash`], a path tool's target per [`Self::path`] (one part; `form` turns its
    /// absolute path, relative ones taken against `cwd`, into the repo-relative form). None
    /// for a call no line prescribes (Skill, other tools).
    pub fn call(
        &self,
        active: &[usize],
        name: &str,
        input: &Value,
        cwd: Option<&str>,
        form: impl Fn(&str) -> String,
    ) -> Option<Prescription> {
        if name == "Bash" {
            return Some(match input.get("command").and_then(Value::as_str) {
                Some(cmd) => self.bash(active, cmd),
                None => Prescription::default(),
            });
        }
        if let Some(t) = target_path(name, input, cwd) {
            let found = self.path(active, &form(&t));
            return Some(Prescription { parts: vec![PartMatch { part: t, found, basis: Vec::new(), others: Vec::new() }] });
        }
        matches!(name, "Glob" | "Grep").then(Prescription::default)
    }

    /// A subagent dispatch (an `Agent`/`Task` call's `input`) against the lines of the
    /// in-context skill docs (SKILL.md and skill files) of `cx`.
    ///
    /// The call's text (`prompt` and `description`) first: the blocks of those docs (a
    /// fenced block, or a paragraph) are scored by the word trigrams they share with it. The
    /// unique best block, when it shares at least [`USED_BLOCK`], is the one the dispatch
    /// was written from, and the dispatch lands in it: on its best line by the line scores
    /// below, else on its line sharing the most trigrams (the first of equals).
    ///
    /// Otherwise each line scores: 4 when it sets `model:` and the call sets a model, 2 when
    /// it names the call's `subagent_type`, 1 for `Task tool` / `Agent tool`, 1 for
    /// `description:` (frontmatter excluded); and, when the call sets a model, a prose
    /// paragraph that talks about the model (the word `model`) scores 3 on its line that
    /// does most (4 when it names the call's model or its family: `opus`, `sonnet`,
    /// `haiku`). A fenced template that spells out a `prompt:` scores nothing when the call
    /// has a prompt of its own ([`PROMPT_WORDS`] words or more) that it does not share
    /// (the template was not used). The unique best line wins; a tie goes to the doc the
    /// session read last ([`InContext::last_read`]) when exactly one of its lines is tied,
    /// else, when the tied lines are all in one doc, to the deepest heading enclosing them
    /// all; otherwise it stays a tie.
    pub fn dispatch(&self, cx: &InContext, input: &Value) -> Match<Line> {
        let str_of = |k: &str| input.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let model = str_of("model").map(str::to_lowercase);
        let family = model.as_deref().and_then(|m| ["opus", "sonnet", "haiku"].into_iter().find(|f| m.contains(f)));
        let ty = str_of("subagent_type");
        let prompt = str_of("prompt").unwrap_or("");
        let call_grams = trigrams(&format!("{prompt}\n{}", str_of("description").unwrap_or("")));
        let own_prompt = words(prompt).len() >= PROMPT_WORDS;

        let base = |line: &str| {
            let t = line.trim_start();
            let mut score = 0;
            if model.is_some() && t.starts_with("model:") {
                score += 4;
            }
            if ty.is_some_and(|ty| line.contains(ty)) {
                score += 2;
            }
            if line.contains("Task tool") || line.contains("Agent tool") {
                score += 1;
            }
            if t.starts_with("description:") {
                score += 1;
            }
            score
        };
        // A prose line about the model: (score, mentions).
        let about_model = |line: &str| {
            let lower = line.to_lowercase();
            let ws = words(&lower);
            let mentions = ws.iter().filter(|w| *w == "model" || *w == "models").count();
            let named = family.is_some_and(|f| ws.iter().any(|w| w == f)) || model.as_deref().is_some_and(|m| lower.contains(m));
            match (mentions, named) {
                (0, false) => (0, 0),
                (n, named) => (3 + u32::from(named), n + usize::from(named)),
            }
        };

        // Blocks of the in-context skill docs, with the trigrams each shares with the call.
        let mut blocks: Vec<(usize, Block, usize)> = Vec::new();
        for &a in &cx.active {
            let doc = &self.store.docs[a];
            if !matches!(doc.kind, SourceKind::Skill | SourceKind::SkillFile) {
                continue;
            }
            for b in text_blocks(&doc.idx) {
                let shared = if call_grams.is_empty() {
                    0
                } else {
                    trigrams(&doc.idx.lines[b.lines.clone()].join("\n")).intersection(&call_grams).count()
                };
                blocks.push((a, b, shared));
            }
        }

        // The block the dispatch was written from.
        let text = || blocks.iter().filter(|b| b.1.kind != BlockKind::Heading);
        let best = text().map(|b| b.2).max().unwrap_or(0);
        if best >= USED_BLOCK && text().filter(|b| b.2 == best).count() == 1 {
            let (a, b, _) = text().find(|b| b.2 == best).expect("the best block");
            let lines = &self.store.docs[*a].idx.lines;
            // (base score, shared trigrams, earlier line first).
            let pick = b
                .lines
                .clone()
                .map(|i| {
                    let line = &lines[i];
                    let shared = trigrams(line).intersection(&call_grams).count();
                    (base(line), shared, std::cmp::Reverse(i))
                })
                .max()
                .expect("a block has lines");
            return Match::One((*a, pick.2 .0 as u32 + 1));
        }

        let mut cands: Vec<(u32, Line)> = Vec::new();
        for (a, b, _) in &blocks {
            let lines = &self.store.docs[*a].idx.lines;
            if b.kind == BlockKind::Code && own_prompt && b.lines.clone().any(|i| lines[i].trim_start().starts_with("prompt:")) {
                continue;
            }
            for i in b.lines.clone() {
                let score = base(&lines[i]);
                if score > 0 {
                    cands.push((score, (*a, i as u32 + 1)));
                }
            }
            if b.kind == BlockKind::Prose && model.is_some() {
                // The paragraph's line that talks about the model most (the first of equals).
                let best = b
                    .lines
                    .clone()
                    .map(|i| (about_model(&lines[i]), std::cmp::Reverse(i)))
                    .max()
                    .filter(|((score, _), _)| *score > 0);
                if let Some(((score, _), std::cmp::Reverse(i))) = best {
                    cands.push((score, (*a, i as u32 + 1)));
                }
            }
        }
        match unique_best(cands) {
            Match::Tie(v) => {
                let last: Vec<Line> = v.iter().copied().filter(|l| Some(l.0) == cx.last_read).collect();
                if let [one] = last[..] {
                    return Match::One(one);
                }
                match paths::common_heading(|a| &self.store.docs[a].idx, &v) {
                    Some(h) => Match::One(h),
                    None => Match::Tie(v),
                }
            }
            m => m,
        }
    }

    /// The `needs-approval` finding that predicted Bash command `cmd` (`reason`: the denial
    /// text and code) landing on `lines` ([`ask::predicted_ask`] per doc, in line order):
    /// the line the finding is on (for a variable, where it is set), and the finding.
    pub fn predicted(&self, cmd: &str, reason: &str, lines: &[Line]) -> Option<(Line, &Ask)> {
        let ex = ask::exhibited(cmd, reason);
        if ex.is_empty() {
            return None;
        }
        let mut seen: Vec<usize> = Vec::new();
        for &(d, _) in lines {
            if seen.contains(&d) {
                continue;
            }
            seen.push(d);
            let ls: Vec<u32> = lines.iter().filter(|x| x.0 == d).map(|x| x.1).collect();
            if let Some((at, a)) = ask::predicted_ask(&ex, &self.store.docs[d].asks, &ls) {
                return Some(((d, *at as u32), a));
            }
        }
        None
    }

    /// The reference line that led a session (`cx`) to open skill file `to` (`form`: its
    /// repo-relative path): the line of an in-context doc of the same skill (a SKILL.md
    /// among them) whose ref names it. When several do equally, the one inside the section
    /// of the skill's latest hot line, if exactly one is; else the closest heading enclosing
    /// them all. Only an edge from a current line (pprof's lines are the working tree's): as
    /// `(doc index, current line)`.
    pub fn edge(&self, cx: &InContext, to: usize, form: &str) -> Option<(usize, u32)> {
        let doc = &self.store.docs[to];
        let (SourceKind::SkillFile, Some(sd)) = (doc.kind, &doc.skill_dir) else { return None };
        let same: Vec<usize> = cx.active.iter().copied().filter(|&a| self.store.docs[a].skill_dir == doc.skill_dir).collect();
        if !same.iter().any(|&a| self.store.docs[a].kind == SourceKind::Skill) {
            return None;
        }
        let (a, l) = match self.path(&same, form) {
            Match::One(x) => x,
            Match::Tie(v) => cx
                .hot
                .get(sd)
                .and_then(|&(h, hl)| paths::section_pick(&self.store.docs[h].idx, h, hl, &v))
                .or_else(|| paths::common_heading(|a| &self.store.docs[a].idx, &v))?,
            Match::None => return None,
        };
        self.store.current(a, l).map(|c| (a, c))
    }
}

/// Shared word trigrams that make a block the one a dispatch was written from.
pub const USED_BLOCK: usize = 5;
/// Words a dispatch's prompt needs before a template it shares nothing with is ruled out.
pub const PROMPT_WORDS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    /// A fenced block, delimiters included.
    Code,
    /// A paragraph: consecutive non-blank prose lines.
    Prose,
    /// One heading line.
    Heading,
}

/// A block of a doc's body: its 0-based lines.
#[derive(Debug, Clone)]
struct Block {
    kind: BlockKind,
    lines: std::ops::Range<usize>,
}

/// The blocks of a doc after its frontmatter: fenced blocks, paragraphs and headings. Blank
/// lines are in none.
fn text_blocks(idx: &LineIndex) -> Vec<Block> {
    let kind = |i: usize| {
        if idx.is_heading(i) {
            Some(BlockKind::Heading)
        } else if idx.is_code(i) {
            Some(BlockKind::Code)
        } else if idx.lines[i].trim().is_empty() {
            None
        } else {
            Some(BlockKind::Prose)
        }
    };
    let mut out: Vec<Block> = Vec::new();
    for i in frontmatter_end(&idx.lines)..idx.lines.len() {
        let Some(k) = kind(i) else { continue };
        match out.last_mut() {
            Some(b) if b.kind == k && k != BlockKind::Heading && b.lines.end == i => b.lines.end = i + 1,
            _ => out.push(Block { kind: k, lines: i..i + 1 }),
        }
    }
    out
}

/// Lower-cased alphanumeric words.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// The distinct word trigrams of `text`.
fn trigrams(text: &str) -> std::collections::HashSet<String> {
    words(text).windows(3).map(|w| w.join(" ")).collect()
}

/// The index of the first line after a leading YAML frontmatter block (0 without one).
fn frontmatter_end(lines: &[String]) -> usize {
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return 0;
    }
    lines.iter().skip(1).position(|l| l.trim_end() == "---").map_or(0, |i| i + 2)
}

/// The target path of a path tool, absolute (relative paths against `cwd`).
pub fn target_path(name: &str, input: &Value, cwd: Option<&str>) -> Option<String> {
    let key = match name {
        "Read" | "Edit" | "Write" | "MultiEdit" => "file_path",
        "NotebookEdit" | "NotebookRead" => "notebook_path",
        "Glob" | "Grep" => "path",
        _ => return None,
    };
    let p = input.get(key).and_then(Value::as_str)?;
    Some(match cwd {
        Some(cwd) if !p.starts_with('/') => format!("{}/{}", cwd.trim_end_matches('/'), p),
        _ => p.to_string(),
    })
}
