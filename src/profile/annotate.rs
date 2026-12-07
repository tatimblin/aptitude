//! `profile --annotate`: patch coverage for steering.
//!
//! The steering files changed since a base ref, as diff hunks (with [`CONTEXT`] lines of
//! context), and on each line what the agent did there before and after the change: the
//! subagent dispatches attributed to it (`10× not set → opus`, `5× model: sonnet`) and the
//! tool calls (hot lines: `3× Bash: npm test`). The "before" sessions are attributed against
//! the base ref's text, the "after" sessions against the working tree's; this module only
//! lines the two up on the diff.
//!
//! Unchanged lines show only when something landed on them in either arm (the gaps collapse
//! to `⋮ N unchanged lines`). An added line in a block with nothing attributed after is
//! *untraced*: no dispatch or tool call was placed on it. That is not "ineffective":
//! attribution places a call on the one line that best names it, and the change may have
//! worked through another line.
//!
//! Four renderings, all deterministic: [`Annotation::text`] (terminal), [`Annotation::md`]
//! (a fenced `diff` block GitHub renders, annotation lines `# before …` / `! after …`),
//! [`Annotation::svg`] (a self-contained figure) and [`Annotation::json`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use serde_json::{json, Value};

use super::attrib::{Attribution, CallHit, DispatchAt, DispatchCall, INHERIT, NO_LOG};
use crate::attribute::versions::line_map;

/// Lines of context kept around each change.
pub const CONTEXT: usize = 2;

/// One changed steering file: its text at the base ref and in the working tree (empty when
/// absent).
#[derive(Debug, Clone)]
pub struct FileDiff {
    /// Repo-relative path.
    pub path: String,
    /// Text at the base ref.
    pub old: String,
    /// Working-tree text.
    pub new: String,
}

/// One arm (the sessions before or after the change), attributed.
#[derive(Debug, Clone, Default)]
pub struct ArmInput {
    /// Every main-log dispatch, where it landed ([`super::attrib::Attribution::dispatch_calls`]).
    pub calls: Vec<DispatchCall>,
    /// Every tool call on a current line ([`super::attrib::Attribution::call_hits`]).
    pub hits: Vec<CallHit>,
    /// Tool calls traced to a steering line at all (current or not).
    pub traced: usize,
    /// Sessions read.
    pub sessions: usize,
    /// Session log → the repo-relative steering paths it had in context (loaded, invoked
    /// or opened); see [`in_context`].
    pub in_context: BTreeMap<PathBuf, BTreeSet<String>>,
}

impl ArmInput {
    /// An arm from its attribution.
    pub fn of(a: Attribution, sessions: usize, in_context: BTreeMap<PathBuf, BTreeSet<String>>) -> Self {
        let traced = a.considered.saturating_sub(a.unattributed) as usize;
        ArmInput { calls: a.dispatch_calls, hits: a.call_hits, traced, sessions, in_context }
    }

    /// Sessions that had `path` in context.
    fn sessions_with(&self, path: &str) -> usize {
        self.in_context.values().filter(|s| s.contains(path)).count()
    }
}

/// Which arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Arm {
    /// Sessions on the base ref's steering.
    Before,
    /// Sessions on the working tree's.
    After,
}

impl Arm {
    fn word(self) -> &'static str {
        match self {
            Arm::Before => "before",
            Arm::After => "after",
        }
    }
}

/// Dispatches with one requested model that ran on one model family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// Dispatches.
    pub n: u64,
    /// The call's `model`; `None` when it set none.
    pub requested: Option<String>,
    /// The family of the model its subagent ran on (`opus`, `sonnet`, `haiku`, ...; `no log`
    /// without a subagent log).
    pub ran: String,
}

impl Chip {
    /// `not set → opus`, `model: sonnet`, `model: sonnet → opus`.
    pub fn label(&self) -> String {
        match &self.requested {
            None => format!("not set → {}", self.ran),
            Some(r) if family(r) == self.ran => format!("model: {r}"),
            Some(r) => format!("model: {r} → {}", self.ran),
        }
    }
    /// `10× not set → opus`.
    pub fn text(&self) -> String {
        format!("{}× {}", self.n, self.label())
    }
}

/// The family of a model id or alias: `claude-opus-5-5` → `opus`.
pub fn family(model: &str) -> String {
    if model == NO_LOG {
        return "no log".into();
    }
    let l = model.to_ascii_lowercase();
    for f in ["opus", "sonnet", "haiku"] {
        if l.contains(f) {
            return f.into();
        }
    }
    l.strip_prefix("claude-").unwrap_or(&l).to_string()
}

/// Chips of `calls`, most dispatches first.
fn chips<'a>(calls: impl IntoIterator<Item = &'a DispatchCall>) -> Vec<Chip> {
    let mut by: BTreeMap<(Option<String>, String), u64> = BTreeMap::new();
    for c in calls {
        let req = (c.requested != INHERIT).then(|| c.requested.clone());
        *by.entry((req, family(&c.actual))).or_default() += 1;
    }
    let mut v: Vec<Chip> = by.into_iter().map(|((requested, ran), n)| Chip { n, requested, ran }).collect();
    v.sort_by(|a, b| b.n.cmp(&a.n).then_with(|| a.label().cmp(&b.label())));
    v
}

fn chips_text(cs: &[Chip]) -> String {
    cs.iter().map(Chip::text).collect::<Vec<_>>().join(", ")
}

/// Longest shape shown in a label.
const SHAPE_CHARS: usize = 40;

/// Tool calls of one tool and shape on a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallChip {
    /// Calls.
    pub n: u64,
    /// Tool (`Bash`, `Read`, ...).
    pub tool: String,
    /// What it ran, short ([`CallHit::shape`]).
    pub shape: String,
}

impl CallChip {
    /// `Bash: npm test`.
    pub fn label(&self) -> String {
        format!("{}: {}", self.tool, crate::fmt::truncate_chars(&self.shape, SHAPE_CHARS))
    }
    /// `3× Bash: npm test`.
    pub fn text(&self) -> String {
        format!("{}× {}", self.n, self.label())
    }
}

/// Call chips of `hits`, most calls first.
fn call_chips<'a>(hits: impl IntoIterator<Item = &'a CallHit>) -> Vec<CallChip> {
    let mut by: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    for h in hits {
        *by.entry((h.tool.as_str(), h.shape.as_str())).or_default() += 1;
    }
    let mut v: Vec<CallChip> =
        by.into_iter().map(|((tool, shape), n)| CallChip { n, tool: tool.into(), shape: shape.into() }).collect();
    v.sort_by(|a, b| b.n.cmp(&a.n).then_with(|| a.label().cmp(&b.label())));
    v
}

/// What one arm did on one line: dispatches and tool calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hits {
    /// Subagent dispatches.
    pub dispatches: Vec<Chip>,
    /// Tool calls.
    pub calls: Vec<CallChip>,
}

impl Hits {
    /// Nothing landed.
    pub fn is_empty(&self) -> bool {
        self.dispatches.is_empty() && self.calls.is_empty()
    }
    /// `10× not set → opus, 3× Bash: npm test`: dispatches first.
    pub fn text(&self) -> String {
        self.dispatches.iter().map(Chip::text).chain(self.calls.iter().map(CallChip::text)).collect::<Vec<_>>().join(", ")
    }
    fn json(&self) -> Value {
        json!({
            "dispatches": self.dispatches.iter().map(Chip::json).collect::<Vec<_>>(),
            "tool_calls": self.calls.iter().map(|c| json!({"n": c.n, "tool": c.tool, "shape": c.shape, "label": c.label()})).collect::<Vec<_>>(),
        })
    }
}

impl Chip {
    fn json(&self) -> Value {
        json!({"n": self.n, "requested": self.requested, "ran": self.ran, "label": self.label()})
    }
}

/// A diff row's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    /// In both texts.
    Same,
    /// Only in the base text.
    Removed,
    /// Only in the working tree's.
    Added,
}

impl Tag {
    fn sign(self) -> char {
        match self {
            Tag::Same => ' ',
            Tag::Removed => '-',
            Tag::Added => '+',
        }
    }
}

/// What a row says about the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Nothing to say.
    None,
    /// An added line with dispatches or tool calls attributed after.
    Hit,
    /// An added line with none, in a block whose other lines have some.
    SameBlock,
    /// An added line in a block with nothing attributed after; `first`: the block's first
    /// such line.
    Untraced { first: bool },
    /// An unchanged or removed line with something attributed in either arm.
    Attributed,
}

impl Mark {
    /// The JSON name: `null`, `hit`, `same_block`, `untraced`, `attributed`.
    fn name(self) -> Option<&'static str> {
        match self {
            Mark::None => None,
            Mark::Hit => Some("hit"),
            Mark::SameBlock => Some("same_block"),
            Mark::Untraced { .. } => Some("untraced"),
            Mark::Attributed => Some("attributed"),
        }
    }
}

/// One diff row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Kind.
    pub tag: Tag,
    /// 1-based line in the base text.
    pub old: Option<u32>,
    /// 1-based line in the working tree's.
    pub new: Option<u32>,
    /// The line.
    pub text: String,
    /// What the before sessions did on `old`.
    pub before: Hits,
    /// What the after sessions did on `new`.
    pub after: Hits,
    /// What it says.
    pub mark: Mark,
}

/// A row, or a gap of unchanged lines not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// A row.
    Row(Row),
    /// Unchanged lines skipped.
    Gap(usize),
}

/// A note under a file (or under the whole annotation): dispatches that landed on no line
/// of the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// Arm.
    pub arm: Arm,
    /// Dispatches.
    pub chips: Vec<Chip>,
    /// Where they landed (`landed on no line`, ...).
    pub what: String,
}

impl Note {
    fn text(&self) -> String {
        format!("{}: {} {}", self.arm.word(), chips_text(&self.chips), self.what)
    }
}

/// One changed file, annotated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAnn {
    /// Repo-relative path.
    pub path: String,
    /// Rows and gaps.
    pub lines: Vec<Line>,
    /// Sessions with the file in context: (before, after).
    pub in_context: (Option<usize>, Option<usize>),
    /// Dispatches on no line of the file that still belong with it.
    pub notes: Vec<Note>,
}

/// The header's figures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    /// Sessions: (before, after).
    pub sessions: (usize, usize),
    /// Dispatches: (before, after).
    pub dispatches: (usize, usize),
    /// Dispatches that set a model: (before, after).
    pub set_model: (usize, usize),
    /// Changed blocks with added text.
    pub blocks: usize,
    /// Of those, the blocks with dispatches or tool calls attributed after.
    pub blocks_hit: usize,
    /// After-dispatches on added lines.
    pub on_changed: usize,
    /// Dispatches on no line at all: (before, after).
    pub unattributed: (usize, usize),
    /// Tool calls traced to a steering line: (before, after).
    pub calls: (usize, usize),
    /// After tool calls on added lines (a call counted once however many lines it hit).
    pub calls_on_changed: usize,
}

/// The whole annotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    /// The base, as shown (`HEAD (d4b6d3b)`).
    pub base: String,
    /// Header figures.
    pub summary: Summary,
    /// Changed steering files, in path order.
    pub files: Vec<FileAnn>,
    /// Dispatches outside the diff's files, or on no line with no file to place them under.
    pub notes: Vec<Note>,
}

/// Diff rows of `old` → `new`: `(tag, old line, new line, text)`.
fn diff_rows(old: &str, new: &str) -> Vec<(Tag, Option<u32>, Option<u32>, String)> {
    let o: Vec<&str> = old.lines().collect();
    let n: Vec<&str> = new.lines().collect();
    let map = line_map(&o, &n);
    let mut rows = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < o.len() {
        match map[i] {
            Some(t) => {
                let t = t as usize - 1;
                while j < t {
                    rows.push((Tag::Added, None, Some(j as u32 + 1), n[j].to_string()));
                    j += 1;
                }
                rows.push((Tag::Same, Some(i as u32 + 1), Some(j as u32 + 1), n[j].to_string()));
                j += 1;
            }
            None => rows.push((Tag::Removed, Some(i as u32 + 1), None, o[i].to_string())),
        }
        i += 1;
    }
    while j < n.len() {
        rows.push((Tag::Added, None, Some(j as u32 + 1), n[j].to_string()));
        j += 1;
    }
    rows
}

/// Calls of an arm grouped by where they landed: `(path, line)` → calls.
type ByLine<'a> = BTreeMap<(&'a str, u32), Vec<&'a DispatchCall>>;

fn by_line(calls: &[DispatchCall]) -> ByLine<'_> {
    let mut m: ByLine = BTreeMap::new();
    for c in calls {
        if let Some((p, DispatchAt::Line(l))) = &c.at {
            m.entry((p.as_str(), *l)).or_default().push(c);
        }
    }
    m
}

/// Tool calls of an arm by line: `(path, line)` → calls.
type HitsByLine<'a> = BTreeMap<(&'a str, u32), Vec<&'a CallHit>>;

fn hits_by_line(hits: &[CallHit]) -> HitsByLine<'_> {
    let mut m: HitsByLine = BTreeMap::new();
    for h in hits {
        m.entry((h.path.as_str(), h.line)).or_default().push(h);
    }
    m
}

/// Annotate `files` (base text → working tree) with the dispatches and tool calls of
/// `before` (attributed against the base text) and `after` (against the working tree).
/// `base`: the base as shown.
pub fn annotate(base: &str, files: &[FileDiff], before: &ArmInput, after: &ArmInput) -> Annotation {
    let (bl, al) = (by_line(&before.calls), by_line(&after.calls));
    let (bh, ah) = (hits_by_line(&before.hits), hits_by_line(&after.hits));
    // After tool calls on added lines: (session, id).
    let mut on_changed: BTreeSet<(&PathBuf, &str)> = BTreeSet::new();
    let mut summary = Summary {
        calls: (before.traced, after.traced),
        sessions: (before.sessions, after.sessions),
        dispatches: (before.calls.len(), after.calls.len()),
        set_model: (
            before.calls.iter().filter(|c| c.requested != INHERIT).count(),
            after.calls.iter().filter(|c| c.requested != INHERIT).count(),
        ),
        unattributed: (
            before.calls.iter().filter(|c| c.at.is_none()).count(),
            after.calls.iter().filter(|c| c.at.is_none()).count(),
        ),
        ..Default::default()
    };
    let mut sorted: Vec<&FileDiff> = files.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let paths: BTreeSet<&str> = sorted.iter().map(|f| f.path.as_str()).collect();
    let mut out_files = Vec::new();
    for f in sorted {
        let raw = diff_rows(&f.old, &f.new);
        let mut rows: Vec<Row> = raw
            .into_iter()
            .map(|(tag, old, new, text)| {
                let get = |m: &ByLine, h: &HitsByLine, l: Option<u32>| {
                    let Some(k) = l.map(|l| (f.path.as_str(), l)) else { return Hits::default() };
                    Hits {
                        dispatches: m.get(&k).map(|v| chips(v.iter().copied())).unwrap_or_default(),
                        calls: h.get(&k).map(|v| call_chips(v.iter().copied())).unwrap_or_default(),
                    }
                };
                if let (Tag::Added, Some(l)) = (tag, new) {
                    for h in ah.get(&(f.path.as_str(), l)).into_iter().flatten() {
                        on_changed.insert((&h.session, h.id.as_str()));
                    }
                }
                Row { tag, before: get(&bl, &bh, old), after: get(&al, &ah, new), old, new, text, mark: Mark::None }
            })
            .collect();
        // Blocks: runs of changed rows.
        let mut k = 0;
        while k < rows.len() {
            if rows[k].tag == Tag::Same {
                k += 1;
                continue;
            }
            let start = k;
            while k < rows.len() && rows[k].tag != Tag::Same {
                k += 1;
            }
            let added = |r: &Row| r.tag == Tag::Added && !r.text.trim().is_empty();
            let block = start..k;
            if !rows[block.clone()].iter().any(added) {
                continue;
            }
            summary.blocks += 1;
            let hit = rows[block.clone()].iter().any(|r| r.tag == Tag::Added && !r.after.is_empty());
            summary.blocks_hit += usize::from(hit);
            let mut first = true;
            for r in &mut rows[block] {
                if r.tag == Tag::Added {
                    summary.on_changed += r.after.dispatches.iter().map(|c| c.n as usize).sum::<usize>();
                }
                if !added(r) {
                    continue;
                }
                r.mark = if !r.after.is_empty() {
                    Mark::Hit
                } else if hit {
                    Mark::SameBlock
                } else {
                    let m = Mark::Untraced { first };
                    first = false;
                    m
                };
            }
        }
        for r in &mut rows {
            if r.mark == Mark::None && (!r.before.is_empty() || !r.after.is_empty()) {
                r.mark = Mark::Attributed;
            }
        }
        // Keep changed rows with their context, and rows with dispatches.
        let mut keep = vec![false; rows.len()];
        for (i, r) in rows.iter().enumerate() {
            if r.tag != Tag::Same {
                for x in keep.iter_mut().take((i + CONTEXT + 1).min(rows.len())).skip(i.saturating_sub(CONTEXT)) {
                    *x = true;
                }
            }
            if !r.before.is_empty() || !r.after.is_empty() {
                keep[i] = true;
            }
        }
        let mut lines = Vec::new();
        let mut last: Option<usize> = None;
        for (i, r) in rows.into_iter().enumerate() {
            if !keep[i] {
                continue;
            }
            if let Some(l) = last {
                if i > l + 1 {
                    lines.push(Line::Gap(i - l - 1));
                }
            }
            lines.push(Line::Row(r));
            last = Some(i);
        }
        let ctx = (
            (before.sessions > 0).then(|| before.sessions_with(&f.path)),
            (after.sessions > 0).then(|| after.sessions_with(&f.path)),
        );
        out_files.push(FileAnn { path: f.path.clone(), lines, in_context: ctx, notes: vec![] });
    }

    // Dispatches on no line of the diff.
    let mut notes = Vec::new();
    for (arm, input) in [(Arm::Before, before), (Arm::After, after)] {
        // The changed files each session had in context or placed dispatches in.
        let mut files_of: BTreeMap<&PathBuf, BTreeSet<&str>> = BTreeMap::new();
        for (session, here) in &input.in_context {
            files_of.entry(session).or_default().extend(here.iter().map(String::as_str).filter(|p| paths.contains(p)));
        }
        for c in &input.calls {
            if let Some((p, _)) = &c.at {
                if paths.contains(p.as_str()) {
                    files_of.entry(&c.session).or_default().insert(p.as_str());
                }
            }
        }
        // (file or none, what) → calls.
        let mut groups: BTreeMap<(Option<&str>, String), Vec<&DispatchCall>> = BTreeMap::new();
        for c in &input.calls {
            let key = match &c.at {
                Some((p, DispatchAt::Line(l))) if !paths.contains(p.as_str()) => (None, format!("on {p}:{l}, outside the diff")),
                Some((_, DispatchAt::Line(_))) => continue,
                Some((p, DispatchAt::File)) if paths.contains(p.as_str()) => {
                    (Some(p.as_str()), "on this file, no line (the skill file read in that turn)".into())
                }
                Some((p, DispatchAt::File)) => (None, format!("on {p}, no line, outside the diff")),
                Some((p, DispatchAt::Off(_))) if paths.contains(p.as_str()) => {
                    (Some(p.as_str()), "on a line of another version of this file".into())
                }
                Some((p, DispatchAt::Off(_))) => (None, format!("on a line of another version of {p}, outside the diff")),
                None => match files_of.get(&c.session).filter(|s| s.len() == 1).and_then(|s| s.iter().next()) {
                    Some(&p) => (Some(p), "landed on no line (in sessions with only this changed file in context)".into()),
                    None => (None, "landed on no line".into()),
                },
            };
            groups.entry(key).or_default().push(c);
        }
        for ((file, what), calls) in groups {
            let note = Note { arm, chips: chips(calls), what };
            match file.and_then(|p| out_files.iter_mut().find(|f| f.path == p)) {
                Some(f) => f.notes.push(note),
                None => notes.push(note),
            }
        }
    }
    summary.calls_on_changed = on_changed.len();
    Annotation { base: base.to_string(), summary, files: out_files, notes }
}

fn ratio(a: Option<usize>, n: usize) -> String {
    a.map_or("-".into(), |a| format!("{a}/{n}"))
}

impl Annotation {
    /// The header lines (text form).
    fn header(&self) -> Vec<String> {
        let s = &self.summary;
        vec![
            format!(
                "steering diff {} → working tree · {} sessions before, {} after · subagent dispatches: {} before, {} after · tool calls on a steering line: {} before, {} after",
                self.base, s.sessions.0, s.sessions.1, s.dispatches.0, s.dispatches.1, s.calls.0, s.calls.1
            ),
            format!("dispatches that set a model: {}/{} before → {}/{} after", s.set_model.0, s.dispatches.0, s.set_model.1, s.dispatches.1),
            format!(
                "changed blocks with anything attributed after: {} of {} · on changed lines after: {}/{} dispatches, {}/{} tool calls",
                s.blocks_hit, s.blocks, s.on_changed, s.dispatches.1, s.calls_on_changed, s.calls.1
            ),
            format!("dispatches on no line: {} before, {} after", s.unattributed.0, s.unattributed.1),
        ]
    }

    fn in_context(&self, f: &FileAnn) -> String {
        let s = &self.summary;
        format!("in context: before {} sessions, after {}", ratio(f.in_context.0, s.sessions.0), ratio(f.in_context.1, s.sessions.1))
    }

    /// Terminal text: per file, `before | after | old | new | line`, like `pprof -list`.
    pub fn text(&self) -> String {
        let mut o = String::new();
        for h in self.header() {
            let _ = writeln!(o, "{h}");
        }
        let cell = |cs: &Hits, mark: Mark, after: bool| -> String {
            if !cs.is_empty() {
                return cs.text();
            }
            match (after, mark) {
                (true, Mark::SameBlock) => "↑ same block".into(),
                (true, Mark::Untraced { first: true }) => "untraced".into(),
                (true, Mark::Untraced { first: false }) => "↑ untraced".into(),
                _ => ".".into(),
            }
        };
        let width = |after: bool| {
            self.files
                .iter()
                .flat_map(|f| &f.lines)
                .filter_map(|l| match l {
                    Line::Row(r) => Some(cell(if after { &r.after } else { &r.before }, r.mark, after).chars().count()),
                    Line::Gap(_) => None,
                })
                .max()
                .unwrap_or(0)
                .max(10)
        };
        let (wb, wa) = (width(false), width(true));
        for f in &self.files {
            let _ = writeln!(o, "\n{}   {}", f.path, self.in_context(f));
            let _ = writeln!(o, "{:<wb$}  {:<wa$}  {:>4} {:>4}", "before", "after", "old", "new");
            for l in &f.lines {
                match l {
                    Line::Gap(n) => {
                        let _ = writeln!(o, "{:<wb$}  {:<wa$}  {:>4} {:>4}   ⋮ {}", "", "", "", "", unchanged(*n));
                    }
                    Line::Row(r) => {
                        let num = |x: Option<u32>| x.map(|x| x.to_string()).unwrap_or_default();
                        let line = format!(
                            "{:<wb$}  {:<wa$}  {:>4} {:>4} {} {}",
                            cell(&r.before, r.mark, false),
                            cell(&r.after, r.mark, true),
                            num(r.old),
                            num(r.new),
                            r.tag.sign(),
                            r.text
                        );
                        let _ = writeln!(o, "{}", line.trim_end());
                    }
                }
            }
            for n in &f.notes {
                let _ = writeln!(o, "  ({})", n.text());
            }
        }
        if !self.notes.is_empty() {
            let _ = writeln!(o);
            for n in &self.notes {
                let _ = writeln!(o, "({})", n.text());
            }
        }
        o
    }

    /// Markdown: the header, then per file a fenced `diff` block with annotation lines
    /// (`# before: …`, `! after: …`) under the lines they belong to.
    pub fn md(&self) -> String {
        let s = &self.summary;
        let mut o = String::new();
        let _ = writeln!(
            o,
            "**Steering diff `{}` → working tree: what the agent did on each changed line.** {} sessions before, {} after; subagent dispatches: {} before, {} after; tool calls on a steering line: {} before, {} after.\n",
            self.base, s.sessions.0, s.sessions.1, s.dispatches.0, s.dispatches.1, s.calls.0, s.calls.1
        );
        let _ = writeln!(o, "- dispatches that set a model: **{}/{} → {}/{}**", s.set_model.0, s.dispatches.0, s.set_model.1, s.dispatches.1);
        let _ = writeln!(
            o,
            "- changed blocks with anything attributed after: **{} of {}**; on changed lines after: {}/{} dispatches, {}/{} tool calls",
            s.blocks_hit, s.blocks, s.on_changed, s.dispatches.1, s.calls_on_changed, s.calls.1
        );
        let _ = writeln!(o, "- dispatches on no line: {} before, {} after", s.unattributed.0, s.unattributed.1);
        for f in &self.files {
            let _ = writeln!(o, "\n`{}` — {}\n", f.path, self.in_context(f));
            let mut body = vec![format!("--- a/{}", f.path), format!("+++ b/{}", f.path)];
            let rows: Vec<&Row> = f.lines.iter().filter_map(|l| if let Line::Row(r) = l { Some(r) } else { None }).collect();
            let mut ri = 0;
            for l in &f.lines {
                match l {
                    Line::Gap(n) => body.push(format!("@@ ⋮ {} @@", unchanged(*n))),
                    Line::Row(r) => {
                        ri += 1;
                        body.push(format!("{}{}", r.tag.sign(), r.text));
                        if !r.before.is_empty() {
                            body.push(format!("# before: {}", r.before.text()));
                        }
                        if !r.after.is_empty() {
                            body.push(format!("! after: {}", r.after.text()));
                        }
                        // After an untraced block's last untraced line: one note for the block.
                        let untraced = |x: &Row| matches!(x.mark, Mark::Untraced { .. });
                        let later = rows[ri..].iter().take_while(|x| x.tag != Tag::Same).any(|x| untraced(x));
                        if untraced(r) && !later {
                            let first = rows[..ri].iter().rev().take_while(|x| x.tag != Tag::Same).filter(|x| untraced(x)).last();
                            let span = match (first.and_then(|x| x.new), r.new) {
                                (Some(a), Some(b)) if a != b => format!("lines {a}–{b}"),
                                (_, Some(b)) => format!("line {b}"),
                                _ => "these lines".into(),
                            };
                            body.push(format!("! after: untraced — no dispatch or tool call attributed to {span}"));
                        }
                    }
                }
            }
            for n in &f.notes {
                body.push(format!("@@ {} @@", n.text()));
            }
            let fence = fence_for(&body);
            let _ = writeln!(o, "{fence}diff\n{}\n{fence}", body.join("\n"));
        }
        if !self.notes.is_empty() {
            let _ = writeln!(o);
            for n in &self.notes {
                let _ = writeln!(o, "- {}", n.text());
            }
        }
        let _ = writeln!(
            o,
            "\n`# before`: what the sessions on `{}` did on that line; `! after`: the sessions on the working tree. `not set → opus`: a subagent dispatch that set no model and ran on opus; `model: sonnet`: one that asked for sonnet; `Bash: npm test`: tool calls traced to the line. *untraced*: nothing was placed on the added lines (attribution picks one line per call; it is not a verdict on the text).",
            self.base
        );
        o
    }

    /// JSON: what the text, md and svg show. `kind` of a line is `added`, `removed`,
    /// `context` or `gap`; `mark` is `hit`, `same_block`, `untraced`, `attributed` or null.
    pub fn json(&self) -> Value {
        let s = &self.summary;
        let pair = |p: (usize, usize)| json!({"before": p.0, "after": p.1});
        let note = |n: &Note| {
            json!({"arm": n.arm.word(), "what": n.what, "dispatches": n.chips.iter().map(Chip::json).collect::<Vec<_>>()})
        };
        let line = |l: &Line| match l {
            Line::Gap(n) => json!({"kind": "gap", "lines": n}),
            Line::Row(r) => {
                let kind = match r.tag {
                    Tag::Added => "added",
                    Tag::Removed => "removed",
                    Tag::Same => "context",
                };
                json!({
                    "kind": kind,
                    "old": r.old,
                    "new": r.new,
                    "text": r.text,
                    "mark": r.mark.name(),
                    "before": r.before.json(),
                    "after": r.after.json(),
                })
            }
        };
        json!({
            "base": self.base,
            "summary": {
                "sessions": pair(s.sessions),
                "dispatches": pair(s.dispatches),
                "dispatches_set_model": pair(s.set_model),
                "dispatches_on_no_line": pair(s.unattributed),
                "tool_calls_on_steering": pair(s.calls),
                "changed_blocks": s.blocks,
                "changed_blocks_hit": s.blocks_hit,
                "after_on_changed_lines": {"dispatches": s.on_changed, "tool_calls": s.calls_on_changed},
            },
            "files": self.files.iter().map(|f| json!({
                "path": f.path,
                "in_context": {"before": f.in_context.0, "after": f.in_context.1},
                "lines": f.lines.iter().map(line).collect::<Vec<_>>(),
                "notes": f.notes.iter().map(note).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "notes": self.notes.iter().map(note).collect::<Vec<_>>(),
        })
    }
}

/// `1 unchanged line`, `8 unchanged lines`.
fn unchanged(n: usize) -> String {
    format!("{n} unchanged line{}", if n == 1 { "" } else { "s" })
}

/// A backtick fence longer than any backtick run in `lines` (at least three).
fn fence_for(lines: &[String]) -> String {
    let longest = lines
        .iter()
        .map(|l| l.split(|c| c != '`').map(str::len).max().unwrap_or(0))
        .max()
        .unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

// ---- SVG --------------------------------------------------------------------------------

const MONO: &str = "ui-monospace,SFMono-Regular,Menlo,Consolas,monospace";
const SANS: &str = "-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif";
/// Width of one monospace character per pixel of font size.
const MONO_EM: f64 = 0.602;
const CODE_PX: f64 = 12.5;
const CHIP_PX: f64 = 11.5;
const ROW_H: f64 = 26.0;
const GAP_H: f64 = 22.0;
const MARGIN: f64 = 24.0;
const MAX_CODE_CHARS: usize = 104;
const BORDER: &str = "#d0d7de";
const MUTED: &str = "#57606a";

/// The fixed colour of a model family.
fn color(ran: &str) -> &'static str {
    match ran {
        "opus" => "#6a4ce2",
        "sonnet" => "#257de0",
        "haiku" => "#008a17",
        _ => MUTED,
    }
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            ' ' => o.push('\u{a0}'),
            c if (c as u32) < 0x20 && c != '\t' => {}
            '\t' => o.push_str("\u{a0}\u{a0}\u{a0}\u{a0}"),
            c => o.push(c),
        }
    }
    o
}

fn chip_w(c: &Chip) -> f64 {
    c.text().chars().count() as f64 * CHIP_PX * MONO_EM + 16.0
}

/// Tool-call chips shown per cell in the SVG; the rest are `+N more`.
const MAX_CALL_CHIPS: usize = 3;
/// Tool-call chip: neutral, square-cornered (code, not a model).
const CALL_FILL: &str = "#f6f8fa";
const CALL_STROKE: &str = "#8c959f";

fn call_chip_w(c: &CallChip) -> f64 {
    c.text().chars().count() as f64 * CHIP_PX * MONO_EM + 16.0
}

fn more_text(n: usize) -> String {
    format!("+{n} more")
}

/// The chips of a cell, laid out: dispatches, then up to [`MAX_CALL_CHIPS`] tool calls, then
/// `+N more`.
fn hits_w(h: &Hits) -> f64 {
    let shown = h.calls.len().min(MAX_CALL_CHIPS);
    let mut w = h.dispatches.iter().map(|c| chip_w(c) + 6.0).sum::<f64>()
        + h.calls[..shown].iter().map(|c| call_chip_w(c) + 6.0).sum::<f64>();
    if h.calls.len() > shown {
        w += more_text(h.calls.len() - shown).chars().count() as f64 * 6.6 + 6.0;
    }
    w
}

/// One tool-call chip at `(x, y)`; returns its width.
fn call_chip_svg(o: &mut String, c: &CallChip, x: f64, y: f64) -> f64 {
    let w = call_chip_w(c);
    let _ = write!(
        o,
        r##"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="18" rx="3" fill="{CALL_FILL}" stroke="{CALL_STROKE}" stroke-width="1"/><text x="{tx:.1}" y="{ty:.1}" font-family="{MONO}" font-size="{CHIP_PX}" fill="#1f2328"><tspan font-weight="700">{n}×</tspan>{rest}</text>"##,
        tx = x + 8.0,
        ty = y + 13.0,
        n = c.n,
        rest = esc(&format!(" {}", c.label())),
    );
    o.push('\n');
    w
}

/// A cell's chips from `x`.
fn hits_svg(o: &mut String, h: &Hits, x: f64, y: f64) {
    let mut cx = x;
    for c in &h.dispatches {
        cx += chip_svg(o, c, cx, y) + 6.0;
    }
    for c in h.calls.iter().take(MAX_CALL_CHIPS) {
        cx += call_chip_svg(o, c, cx, y) + 6.0;
    }
    if h.calls.len() > MAX_CALL_CHIPS {
        let _ = writeln!(
            o,
            r#"<text x="{cx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12" fill="{MUTED}">{}</text>"#,
            esc(&more_text(h.calls.len() - MAX_CALL_CHIPS)),
            ty = y + 13.0
        );
    }
}

/// One chip at `(x, y)` (top-left; height 18); returns its width.
fn chip_svg(o: &mut String, c: &Chip, x: f64, y: f64) -> f64 {
    let w = chip_w(c);
    let col = color(&c.ran);
    let (fill, stroke, ink, dash) = match c.requested {
        None => ("#ffffff", col, col, " stroke-dasharray=\"3 2\""),
        Some(_) => (col, col, "#ffffff", ""),
    };
    let _ = write!(
        o,
        r#"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="18" rx="9" fill="{fill}" stroke="{stroke}" stroke-width="1.3"{dash}/><text x="{tx:.1}" y="{ty:.1}" font-family="{MONO}" font-size="{CHIP_PX}" fill="{ink}"><tspan font-weight="700">{n}×</tspan>{rest}</text>"#,
        tx = x + 8.0,
        ty = y + 13.0,
        n = c.n,
        rest = esc(&format!(" {}", c.label())),
    );
    o.push('\n');
    w
}

impl Annotation {
    /// A self-contained SVG figure: per file, the diff with before / after chips per line
    /// (dispatches in model colours, tool calls grey and square), a gutter bar (green: added
    /// line with something attributed, amber: untraced, grey: unchanged line with something
    /// attributed), the header figures and a legend. Light background.
    pub fn svg(&self) -> String {
        let s = &self.summary;
        let rows = || self.files.iter().flat_map(|f| &f.lines).filter_map(|l| if let Line::Row(r) = l { Some(r) } else { None });
        let col_b = rows().map(|r| hits_w(&r.before)).fold(0.0, f64::max).max(220.0) + 16.0;
        let col_a = rows().map(|r| hits_w(&r.after)).fold(0.0, f64::max).max(240.0) + 16.0;
        let code_chars = rows().map(|r| r.text.chars().count()).max().unwrap_or(40).clamp(40, MAX_CODE_CHARS) + 3;
        let code_w = code_chars as f64 * CODE_PX * MONO_EM + 24.0;
        let (x_b, x_a) = (MARGIN, MARGIN + col_b);
        let x_bar = x_a + col_a;
        let x_old = x_bar + 6.0;
        let x_new = x_old + 44.0;
        let x_code = x_new + 44.0;
        let right = x_code + code_w;
        let width = right + MARGIN;

        let mut o = String::new();
        let mut y = MARGIN;
        // Title, subtitle, figures.
        let _ = writeln!(
            o,
            r##"<text x="{MARGIN}" y="{ty:.1}" font-family="{SANS}" font-size="19" font-weight="700" fill="#1f2328">Did the changed steering lines change what the agent did?</text>"##,
            ty = y + 16.0
        );
        y += 26.0;
        let subs = [
            format!(
                "Subagent dispatches and tool calls, placed on the steering line each one followed · before = {}, after = working tree",
                self.base
            ),
            format!(
                "{} sessions before, {} after · subagent dispatches: {} before, {} after · tool calls on a steering line: {} before, {} after",
                s.sessions.0, s.sessions.1, s.dispatches.0, s.dispatches.1, s.calls.0, s.calls.1
            ),
        ];
        for sub in subs {
            let _ = writeln!(o, r#"<text x="{MARGIN}" y="{ty:.1}" font-family="{SANS}" font-size="13" fill="{MUTED}">{}</text>"#, esc(&sub), ty = y + 12.0);
            y += 19.0;
        }
        y += 7.0;
        let _ = writeln!(
            o,
            r##"<rect x="{MARGIN}" y="{y:.1}" width="{w:.1}" height="42" rx="6" fill="#f6f8fa" stroke="{BORDER}"/>"##,
            w = right - MARGIN
        );
        let b = |t: String| format!(r#"<tspan font-weight="700" font-size="17">{}</tspan>"#, esc(&t));
        let figures = format!(
            "{} dispatches set a model · {} changed blocks have something attributed after · on changed lines after: {} dispatches, {} tool calls · {} dispatches on no line",
            b(format!("{}/{} → {}/{}", s.set_model.0, s.dispatches.0, s.set_model.1, s.dispatches.1)),
            b(format!("{} of {}", s.blocks_hit, s.blocks)),
            b(format!("{}/{}", s.on_changed, s.dispatches.1)),
            b(format!("{}/{}", s.calls_on_changed, s.calls.1)),
            b(format!("{} before, {} after", s.unattributed.0, s.unattributed.1)),
        )
        .replace(" · ", "\u{a0}\u{a0}·\u{a0}\u{a0}");
        let _ = writeln!(o, r##"<text x="{tx}" y="{ty:.1}" font-family="{SANS}" font-size="14" fill="#1f2328">{figures}</text>"##, tx = MARGIN + 14.0, ty = y + 27.0);
        y += 42.0 + 22.0;

        for f in &self.files {
            let top = y;
            // Caption.
            let _ = writeln!(o, r##"<rect x="{MARGIN}" y="{y:.1}" width="{w:.1}" height="30" fill="#f6f8fa"/>"##, w = right - MARGIN);
            let _ = writeln!(
                o,
                r##"<text x="{tx}" y="{ty:.1}" font-family="{MONO}" font-size="13" font-weight="700" fill="#1f2328">{}</text>"##,
                esc(&f.path),
                tx = MARGIN + 10.0,
                ty = y + 19.5
            );
            let cx = MARGIN + 10.0 + f.path.chars().count() as f64 * 13.0 * MONO_EM + 14.0;
            let _ = writeln!(
                o,
                r#"<text x="{cx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12" fill="{MUTED}">{}</text>"#,
                esc(&format!("in the agent's context in {} sessions before, {} after", ratio(f.in_context.0, s.sessions.0), ratio(f.in_context.1, s.sessions.1))),
                ty = y + 19.5
            );
            y += 30.0;
            let _ = writeln!(o, r#"<line x1="{MARGIN}" y1="{y:.1}" x2="{right:.1}" y2="{y:.1}" stroke="{BORDER}"/>"#);
            // Column heads.
            for (x, t) in [(x_b, format!("BEFORE ({})", self.base)), (x_a, "AFTER (WORKING TREE)".to_string()), (x_code, "STEERING (DIFF)".to_string())] {
                let _ = writeln!(
                    o,
                    r#"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="11" font-weight="600" letter-spacing=".4" fill="{MUTED}">{}</text>"#,
                    esc(&t),
                    tx = x + 8.0,
                    ty = y + 16.0
                );
            }
            y += 24.0;
            let _ = writeln!(o, r#"<line x1="{MARGIN}" y1="{y:.1}" x2="{right:.1}" y2="{y:.1}" stroke="{BORDER}"/>"#);
            let rows_top = y;
            for l in &f.lines {
                match l {
                    Line::Gap(n) => {
                        let _ = writeln!(o, r##"<rect x="{MARGIN}" y="{y:.1}" width="{w:.1}" height="{GAP_H}" fill="#f6f8fa"/>"##, w = right - MARGIN);
                        let _ = writeln!(
                            o,
                            r##"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12" fill="#8c959f">⋮ {}</text>"##,
                            unchanged(*n),
                            tx = x_code + 8.0,
                            ty = y + 15.0
                        );
                        y += GAP_H;
                    }
                    Line::Row(r) => {
                        let code_bg = match r.tag {
                            Tag::Added => Some("#e6ffec"),
                            Tag::Removed => Some("#ffebe9"),
                            Tag::Same => None,
                        };
                        if let Some(bg) = code_bg {
                            let _ = writeln!(o, r#"<rect x="{x_old:.1}" y="{y:.1}" width="{w:.1}" height="{ROW_H}" fill="{bg}"/>"#, w = right - x_old);
                        }
                        let (after_bg, bar) = match r.mark {
                            Mark::Hit | Mark::SameBlock => (Some("#dafbe1"), Some("#1a7f37")),
                            Mark::Untraced { .. } => (Some("#fff8c5"), Some("#d4a72c")),
                            Mark::Attributed => (None, Some("#8c959f")),
                            Mark::None => (None, None),
                        };
                        if let Some(bg) = after_bg {
                            let _ = writeln!(o, r#"<rect x="{x_a:.1}" y="{y:.1}" width="{col_a:.1}" height="{ROW_H}" fill="{bg}"/>"#);
                        }
                        if let Some(c) = bar {
                            let _ = writeln!(o, r#"<rect x="{x_bar:.1}" y="{y:.1}" width="6" height="{ROW_H}" fill="{c}"/>"#);
                        }
                        hits_svg(&mut o, &r.before, x_b + 8.0, y + 4.0);
                        hits_svg(&mut o, &r.after, x_a + 8.0, y + 4.0);
                        let note = match r.mark {
                            Mark::SameBlock => Some(("↑ same block", "#1a7f37")),
                            Mark::Untraced { first: true } => Some(("untraced: nothing attributed", "#9a6700")),
                            Mark::Untraced { first: false } => Some(("↑", "#9a6700")),
                            _ => None,
                        };
                        if let Some((t, c)) = note {
                            let _ = writeln!(
                                o,
                                r#"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12" fill="{c}">{}</text>"#,
                                esc(t),
                                tx = x_a + 8.0,
                                ty = y + 17.0
                            );
                        }
                        for (x, v) in [(x_old + 36.0, r.old), (x_new + 36.0, r.new)] {
                            if let Some(v) = v {
                                let _ = writeln!(
                                    o,
                                    r##"<text x="{x:.1}" y="{ty:.1}" text-anchor="end" font-family="{MONO}" font-size="12" fill="#8c959f">{v}</text>"##,
                                    ty = y + 17.0
                                );
                            }
                        }
                        let text = crate::fmt::truncate_chars(&r.text, MAX_CODE_CHARS);
                        let _ = writeln!(
                            o,
                            r##"<text x="{tx:.1}" y="{ty:.1}" font-family="{MONO}" font-size="{CODE_PX}" fill="#1f2328">{}</text>"##,
                            esc(&format!("{} {}", r.tag.sign(), text)),
                            tx = x_code + 8.0,
                            ty = y + 17.0
                        );
                        y += ROW_H;
                    }
                }
            }
            // Column rules and the frame.
            for x in [x_a, x_bar] {
                let _ = writeln!(o, r#"<line x1="{x:.1}" y1="{t:.1}" x2="{x:.1}" y2="{y:.1}" stroke="{BORDER}"/>"#, t = rows_top - 24.0);
            }
            let _ = writeln!(
                o,
                r#"<rect x="{MARGIN}" y="{top:.1}" width="{w:.1}" height="{h:.1}" fill="none" stroke="{BORDER}"/>"#,
                w = right - MARGIN,
                h = y - top
            );
            y += 6.0;
            for n in &f.notes {
                let _ = writeln!(o, r#"<text x="{MARGIN}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">{}</text>"#, esc(&n.text()), ty = y + 13.0);
                y += 20.0;
            }
            y += 22.0;
        }
        for n in &self.notes {
            let _ = writeln!(o, r#"<text x="{MARGIN}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">{}</text>"#, esc(&n.text()), ty = y + 13.0);
            y += 20.0;
        }
        if !self.notes.is_empty() {
            y += 10.0;
        }
        // Legend.
        let mut x = MARGIN;
        let ly = y;
        let sw = |o: &mut String, x: &mut f64, c: &str, t: &str| {
            let _ = writeln!(o, r#"<rect x="{x:.1}" y="{ry:.1}" width="6" height="14" fill="{c}"/>"#, ry = ly + 2.0);
            let _ = writeln!(o, r#"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">{}</text>"#, esc(t), tx = *x + 11.0, ty = ly + 13.5);
            *x += 11.0 + t.chars().count() as f64 * 6.3 + 22.0;
        };
        sw(&mut o, &mut x, "#1a7f37", "added line, something attributed to it");
        sw(&mut o, &mut x, "#d4a72c", "added line, nothing attributed (untraced)");
        sw(&mut o, &mut x, "#8c959f", "unchanged line with something attributed");
        let y2 = ly + 26.0;
        let mut x = MARGIN;
        let legend = |o: &mut String, x: &mut f64, c: Chip, t: &str| {
            let w = chip_svg(o, &c, *x, y2);
            let _ = writeln!(o, r#"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">{}</text>"#, esc(t), tx = *x + w + 6.0, ty = y2 + 13.5);
            *x += w + 6.0 + t.chars().count() as f64 * 6.3 + 24.0;
        };
        legend(&mut o, &mut x, Chip { n: 1, requested: None, ran: "opus".into() }, "dashed: no model set on the call (inherited the session's)");
        legend(&mut o, &mut x, Chip { n: 1, requested: Some("sonnet".into()), ran: "sonnet".into() }, "solid: model set on the call");
        let w = call_chip_svg(&mut o, &CallChip { n: 1, tool: "Bash".into(), shape: "npm test".into() }, x, y2);
        let _ = writeln!(
            o,
            r#"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">grey: tool calls traced to the line</text>"#,
            tx = x + w + 6.0,
            ty = y2 + 13.5
        );
        let y3 = y2 + 26.0;
        let mut x = MARGIN;
        let _ = writeln!(o, r#"<text x="{x:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">colour = model it ran on:</text>"#, ty = y3 + 13.5);
        x += 170.0;
        for fam in ["opus", "sonnet", "haiku"] {
            let _ = writeln!(o, r#"<rect x="{x:.1}" y="{ry:.1}" width="12" height="12" rx="3" fill="{c}"/>"#, ry = y3 + 3.0, c = color(fam));
            let _ = writeln!(o, r#"<text x="{tx:.1}" y="{ty:.1}" font-family="{SANS}" font-size="12.5" fill="{MUTED}">{fam}</text>"#, tx = x + 17.0, ty = y3 + 13.5);
            x += 17.0 + fam.len() as f64 * 6.8 + 18.0;
        }
        let height = y3 + 20.0 + MARGIN;
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {width:.0} {height:.0}\">\n<rect width=\"100%\" height=\"100%\" fill=\"#ffffff\"/>\n{o}</svg>\n"
        )
    }
}

/// Per session log, the repo-relative steering paths it had in context: loaded at startup
/// or later, invoked (a SKILL.md), or opened (a skill file). One profile per session.
pub fn in_context(ctx: &super::measure::Context, sessions: &[super::session::Session]) -> BTreeMap<PathBuf, BTreeSet<String>> {
    let mut out: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for s in sessions {
        let p = super::measure::measure(ctx, std::slice::from_ref(s), Default::default());
        let mut here: BTreeSet<String> = BTreeSet::new();
        for r in &p.sources {
            if r.measured.as_ref().is_some_and(|m| m.sessions_loaded > 0) {
                here.insert(r.source.clone());
            }
        }
        for sk in &p.skills {
            if sk.measured.as_ref().is_some_and(|m| m.invoked_sessions > 0) {
                if let Some(d) = ctx.skills.iter().find(|d| d.name == sk.skill) {
                    here.insert(d.skill_md.to_string_lossy().into_owned());
                }
            }
        }
        for sf in &p.skill_files {
            for f in &sf.files {
                if f.opened > 0 {
                    here.insert(f.path.clone());
                }
            }
        }
        out.entry(s.path.clone()).or_default().extend(here);
    }
    out
}

#[cfg(test)]
mod tests;
