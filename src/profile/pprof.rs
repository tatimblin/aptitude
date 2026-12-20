//! `profile --pprof`: the profile as a pprof `Profile` (gzipped protobuf, `profile.proto`),
//! hand-encoded, for `go tool pprof -http=: profile.pb.gz`.
//!
//! Stacks go into the markdown the way pprof stacks go into functions, root first:
//! - `skill:<name>` › `<file>` (SKILL.md, references/x.md, scripts/y.py) › one frame per
//!   heading on the path to the item (`# Title` › `## Section` › `### Sub`) › the item;
//! - a skill file reached through a reference sits under that reference:
//!   `skill:<name>` › SKILL.md › `## Heading` › `→ references/x.md` › references/x.md › …;
//! - `skill:<name>` › `(listing)`: the skill's listing entry (name + description);
//! - `loaded` › `<file>` › headings › item: CLAUDE.md, rules, AGENTS.md and the other files
//!   the sessions loaded;
//! - `other` › `<file>`: attributed lines of files placed nowhere else.
//!
//! Headings and items come from the steering model (each item has its `section` path and
//! `lines`). Heading frames are named by the heading line (`## Section`), items by their
//! first ~50 characters; every frame of a repo file has `filename` = the repo-relative path.
//! An item's values are spread over its lines (one location per line of the same
//! function), so `go tool pprof -list` and the source view (run from the repo root) put the
//! values on the markdown lines while the flame graph shows one box per item.
//!
//! Sample types (every sample carries all of them; unused ones are zero): see
//! [`SAMPLE_TYPES`] and `docs/profile.md`. Samples carry string labels for the session
//! group they come from (`origin`, `test`, `arm`, `model`, `steering_hash`, and the
//! `--label` pairs, those on every sample), `agent` on hot lines, `requested_model` /
//! `subagent_model` / `subagent_type` on `dispatches` and `subagent_tokens`, and `n` /
//! `n_as_is` (num) on `effect`.
//!
//! A subagent dispatch (`Agent`/`Task` call of the main session) hangs
//! [`requested_frame`] › [`subagent_frame`] (`<family>.requested` › `<family>.ran on <id>`,
//! coloured by model family, see [`MODEL_COLOURS`]) under the line that set it up (with a
//! `<line>: <text>` frame when that is not the line its item is named by), or under
//! `<file>` › `(dispatch)` when it landed on a file but no line; dispatches that landed
//! nowhere under `(unattributed dispatch)`. Its values are `dispatches` (1 per call) and
//! `subagent_tokens`; `tokens` is untouched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::attrib::{Attribution, DispatchAt, Entry, HeldTally, Labels, LineHits, OffLine};
use crate::attribute::store::Held;
use super::measure::{is_build_artifact, Profile};
use super::render::HotLines;
use crate::ledger::{Arm, RunRecord};
use crate::steering::{ItemKind, SkillDir, SourceKind, SteeringModel};

/// Sample type indices, in the order they are declared.
pub const TOKENS: usize = 0;
/// `invocations`.
pub const INVOCATIONS: usize = 1;
/// `opens`.
pub const OPENS: usize = 2;
/// `loads`.
pub const LOADS: usize = 3;
/// `actions`: tool calls attributed to a line.
pub const ACTIONS: usize = 4;
/// `denials`: of those, denied.
pub const DENIALS: usize = 5;
/// `errors`: of those, errored.
pub const ERRORS: usize = 6;
/// `reads`: times a line was read.
pub const READS: usize = 7;
/// `prompts`: of the attributed calls, those the user approved at a permission prompt.
pub const PROMPTS: usize = 8;
/// `weighted_cost`: tokens × API calls the text stayed in context, in input-token
/// equivalents (cache write 1.25, read 0.1).
pub const WEIGHTED_COST: usize = 9;
/// `effect`: |as-is − variant| pass rate, percentage points, on the removed item.
pub const EFFECT: usize = 10;
/// `subagent_tokens`: raw tokens the subagents of the dispatches set up on a line spent.
pub const SUBAGENT_TOKENS: usize = 11;
/// `dispatches`: main-session `Agent`/`Task` calls set up on a line.
pub const DISPATCHES: usize = 12;
/// Number of sample types.
pub const N: usize = 13;

/// `(type, unit)` of each sample value, by index.
pub const SAMPLE_TYPES: [(&str, &str); N] = [
    ("tokens", "tokens"),
    ("invocations", "count"),
    ("opens", "count"),
    ("loads", "count"),
    ("actions", "count"),
    ("denials", "count"),
    ("errors", "count"),
    ("reads", "count"),
    ("prompts", "count"),
    ("weighted_cost", "tokens"),
    ("effect", "percent"),
    ("subagent_tokens", "tokens"),
    ("dispatches", "count"),
];

/// What each sample type measures, by index: written to the profile as one
/// `measure:<type>=<wording>` comment each, so a renderer captions the values without
/// guessing from the type's name.
pub const MEASURES: [&str; N] = [
    "estimated steering tokens",
    "skill invocations",
    "skill file opens",
    "steering loads",
    "tool calls traced to a steering line",
    "denied tool calls traced to a steering line",
    "errored tool calls traced to a steering line",
    "steering line reads (per line, so a long item reads hotter)",
    "tool calls approved at a permission prompt",
    "estimated weighted cost of steering in context (input-token equivalents)",
    "pass-rate gap with an item removed (points; not additive)",
    "raw tokens of dispatched subagents",
    "subagent dispatches",
];

/// Group label keys, in the order they are attached (and the values of `--pprof-split`).
pub const LABEL_KEYS: [&str; 5] = ["origin", "test", "arm", "model", "steering_hash"];

/// Characters of an item's text in its frame name.
const LEAF_CHARS: usize = 50;

/// One sample label: `(key, str, num, num_unit)` string-table indices / value.
type Lab = (i64, i64, i64, i64);

/// An in-memory pprof profile being built.
#[derive(Default)]
pub struct Builder {
    strings: Vec<String>,
    str_idx: HashMap<String, i64>,
    functions: Vec<(u64, i64, i64, i64)>, // id, name, filename, start_line
    fn_idx: HashMap<(String, String, i64), u64>,
    locations: Vec<(u64, u64, i64)>, // id, function id, line
    loc_idx: HashMap<(u64, i64), u64>,
    samples: Vec<(Vec<u64>, [i64; N], Vec<Lab>)>,
    labels: Vec<Lab>,
    /// `profile --label` pairs: on every sample, whatever [`Builder::set_labels`] sets.
    extra: Vec<(String, String)>,
}

impl Builder {
    /// An empty builder.
    pub fn new() -> Self {
        let mut b = Self::default();
        b.s("");
        b
    }

    fn s(&mut self, v: &str) -> i64 {
        if let Some(i) = self.str_idx.get(v) {
            return *i;
        }
        let i = self.strings.len() as i64;
        self.strings.push(v.to_string());
        self.str_idx.insert(v.to_string(), i);
        i
    }

    /// The location of function (`name`, `filename`, `start_line`) at `line`. The name is
    /// stored [`shield`]ed; `filename` as is.
    pub fn frame(&mut self, name: &str, filename: &str, start_line: i64, line: i64) -> u64 {
        self.frame_raw(&shield(name), filename, start_line, line)
    }

    /// [`Builder::frame`] with `name` stored as given: for names built to carry a pprof
    /// colour key ([`requested_frame`], [`subagent_frame`]).
    pub fn frame_raw(&mut self, name: &str, filename: &str, start_line: i64, line: i64) -> u64 {
        let key = (name.to_string(), filename.to_string(), start_line);
        let fid = match self.fn_idx.get(&key) {
            Some(id) => *id,
            None => {
                let id = self.functions.len() as u64 + 1;
                let (n, f) = (self.s(name), self.s(filename));
                self.functions.push((id, n, f, start_line));
                self.fn_idx.insert(key, id);
                id
            }
        };
        if let Some(l) = self.loc_idx.get(&(fid, line)) {
            return *l;
        }
        let id = self.locations.len() as u64 + 1;
        self.locations.push((id, fid, line));
        self.loc_idx.insert((fid, line), id);
        id
    }

    /// The string labels every following sample carries (until the next call), plus the
    /// [`Builder::set_extra`] pairs whose key `labels` does not set.
    pub fn set_labels(&mut self, labels: &[(&str, String)]) {
        let extra: Vec<(String, String)> =
            self.extra.iter().filter(|(k, _)| !labels.iter().any(|(l, _)| l == k)).cloned().collect();
        let mut out: Vec<Lab> = labels.iter().map(|(k, v)| (self.s(k), self.s(v), 0, 0)).collect();
        out.extend(extra.iter().map(|(k, v)| (self.s(k), self.s(v), 0, 0)));
        self.labels = out;
    }

    /// Labels every sample carries from now on (`profile --label`), also the unlabeled ones.
    pub fn set_extra(&mut self, extra: &[(String, String)]) {
        self.extra = extra.to_vec();
        self.set_labels(&[]);
    }

    /// Add `v` of sample type `idx` on `stack` (root first). Zero values are dropped.
    pub fn add(&mut self, stack: &[u64], idx: usize, v: i64) {
        let mut values = [0; N];
        values[idx] = v;
        self.add_values(stack, values, &[], &[]);
    }

    /// Add `values` on `stack` (root first) with the current labels plus `strs` and `nums`
    /// (`(key, value, unit)`). All-zero samples are dropped.
    pub fn add_values(&mut self, stack: &[u64], values: [i64; N], strs: &[(&str, &str)], nums: &[(&str, i64, &str)]) {
        if values.iter().any(|v| *v != 0) {
            self.push(stack, values, strs, nums);
        }
    }

    /// [`Builder::add_values`], keeping all-zero samples.
    pub fn push(&mut self, stack: &[u64], values: [i64; N], strs: &[(&str, &str)], nums: &[(&str, i64, &str)]) {
        let mut labels = self.labels.clone();
        for (k, v) in strs {
            labels.push((self.s(k), self.s(v), 0, 0));
        }
        for (k, n, u) in nums {
            labels.push((self.s(k), 0, *n, self.s(u)));
        }
        let mut leaf_first = stack.to_vec();
        leaf_first.reverse();
        self.samples.push((leaf_first, values, labels));
    }

    /// The encoded (uncompressed) `Profile` message: `comment`, then a
    /// `measure:<type>=<wording>` comment per sample type ([`MEASURES`]).
    pub fn encode(&mut self, comment: &str, time_nanos: i64) -> Vec<u8> {
        let st: Vec<(i64, i64)> = SAMPLE_TYPES.iter().map(|(t, u)| (self.s(t), self.s(u))).collect();
        let comment_idx = self.s(comment);
        let measure_idx: Vec<i64> =
            SAMPLE_TYPES.iter().zip(MEASURES).map(|((t, _), w)| self.s(&format!("measure:{t}={w}"))).collect();
        let default_type = self.s("tokens");
        let mapping_file = self.s("aptitude-steering");
        let mut out = Vec::new();
        for (t, u) in &st {
            let mut m = Vec::new();
            field_varint(&mut m, 1, *t as u64);
            field_varint(&mut m, 2, *u as u64);
            field_bytes(&mut out, 1, &m);
        }
        for (locs, vals, labels) in &self.samples {
            let mut m = Vec::new();
            field_packed(&mut m, 1, locs.iter().copied());
            field_packed(&mut m, 2, vals.iter().map(|v| *v as u64));
            for (k, s, n, u) in labels {
                let mut l = Vec::new();
                field_varint(&mut l, 1, *k as u64);
                if *s != 0 {
                    field_varint(&mut l, 2, *s as u64);
                }
                if *u != 0 {
                    field_varint(&mut l, 3, *n as u64);
                    field_varint(&mut l, 4, *u as u64);
                }
                field_bytes(&mut m, 3, &l);
            }
            field_bytes(&mut out, 2, &m);
        }
        // One mapping that "has" functions, filenames and line numbers, so pprof does not
        // try to symbolize.
        let mut mp = Vec::new();
        field_varint(&mut mp, 1, 1);
        field_varint(&mut mp, 5, mapping_file as u64);
        for f in 7..=10 {
            field_varint(&mut mp, f, 1);
        }
        field_bytes(&mut out, 3, &mp);
        for (id, fid, line) in &self.locations {
            let mut ln = Vec::new();
            field_varint(&mut ln, 1, *fid);
            field_varint(&mut ln, 2, *line as u64);
            let mut m = Vec::new();
            field_varint(&mut m, 1, *id);
            field_varint(&mut m, 2, 1);
            field_bytes(&mut m, 4, &ln);
            field_bytes(&mut out, 4, &m);
        }
        for (id, name, file, start) in &self.functions {
            let mut m = Vec::new();
            field_varint(&mut m, 1, *id);
            field_varint(&mut m, 2, *name as u64);
            // No system_name: pprof treats a function whose name equals its system name as
            // mangled and "demangles" it, cutting `<…>` and `(…)` out of names with `<>[]`.
            field_varint(&mut m, 4, *file as u64);
            field_varint(&mut m, 5, *start as u64);
            field_bytes(&mut out, 5, &m);
        }
        for s in &self.strings {
            field_bytes(&mut out, 6, s.as_bytes());
        }
        if time_nanos > 0 {
            field_varint(&mut out, 9, time_nanos as u64);
        }
        field_varint(&mut out, 13, comment_idx as u64);
        for m in measure_idx {
            field_varint(&mut out, 13, m as u64);
        }
        field_varint(&mut out, 14, default_type as u64);
        out
    }
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn field_varint(out: &mut Vec<u8>, field: u32, v: u64) {
    varint(out, u64::from(field) << 3);
    varint(out, v);
}

fn field_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    varint(out, (u64::from(field) << 3) | 2);
    varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn field_packed(out: &mut Vec<u8>, field: u32, vals: impl Iterator<Item = u64>) {
    let mut m = Vec::new();
    for v in vals {
        varint(&mut m, v);
    }
    field_bytes(out, field, &m);
}

/// A frame name as pprof displays it intact. pprof's UI takes names for Go/C++/Java
/// symbols: the flame graph shortens `a/b/c.d` to `c.d` and offers every suffix after a `.`
/// or `::` for narrow boxes (`SKILL.md` shows as `md`), and `/v2/` is dropped as a Go module
/// version. So every `.` becomes `․` (U+2024 ONE DOT LEADER), `::` becomes `∶∶` (U+2236),
/// and a `/` before `v<digits>/` or `v<digits>.` becomes `∕` (U+2215). They look the same;
/// a regexp `.` still matches them (`-list 'SKILL.md'`), a literal `\.` does not.
pub fn shield(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '.' => out.push('\u{2024}'),
            ':' if chars.get(i + 1) == Some(&':') => {
                out.push_str("\u{2236}\u{2236}");
                i += 1;
            }
            '/' if go_version_at(&chars, i + 1) => out.push('\u{2215}'),
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// `v<digits>` followed by `/` or `.` starts at `i` (what pprof's Go version regexp strips).
fn go_version_at(chars: &[char], i: usize) -> bool {
    if chars.get(i) != Some(&'v') {
        return false;
    }
    let digits = chars[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && matches!(chars.get(i + 1 + digits), Some('/' | '.'))
}

/// An item's frame name: headings by their line, code blocks by their first command
/// ([`code_name`]), everything else (a table: its header row) by [`leaf_name`].
pub fn item_name(kind: ItemKind, text: &str) -> String {
    match kind {
        ItemKind::Heading => text.lines().next().unwrap_or("").trim().to_string(),
        ItemKind::Code => code_name(text),
        _ => leaf_name(text),
    }
}

/// A code block's frame name: its first non-empty, non-comment line, `$ `-prefixed in a
/// shell block (fence language `bash`, `sh`, `shell`, `zsh`, `console`), cut like
/// [`leaf_name`]. A block of comments only is named by its first comment.
pub fn code_name(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let fence = lines.first().map(|l| l.trim_start()).filter(|l| l.starts_with("```") || l.starts_with("~~~"));
    let lang = fence.map(|f| f.trim_start_matches(['`', '~']).split_whitespace().next().unwrap_or("").to_lowercase());
    if fence.is_some() {
        lines.remove(0);
        let closing = |l: &&str| {
            let t = l.trim();
            !t.is_empty() && (t.chars().all(|c| c == '`') || t.chars().all(|c| c == '~'))
        };
        if lines.last().is_some_and(closing) {
            lines.pop();
        }
    }
    let shell = lang.as_deref().is_some_and(|l| ["bash", "sh", "shell", "zsh", "console", "terminal"].contains(&l));
    let is_comment = |l: &str| l.starts_with('#') || l.starts_with("//");
    let body: Vec<&str> = lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let Some(first) = body.iter().find(|l| !is_comment(l)).or_else(|| body.first()) else {
        return leaf_name(&format!("```{}", lang.unwrap_or_default()));
    };
    if shell && !is_comment(first) {
        leaf_name(&format!("$ {}", first.trim_start_matches('$').trim_start()))
    } else {
        leaf_name(first)
    }
}

/// An item's frame name: its first non-blank line, whitespace collapsed, at most
/// [`LEAF_CHARS`] characters (`…` when cut).
pub fn leaf_name(text: &str) -> String {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= LEAF_CHARS {
        collapsed
    } else {
        let cut: String = collapsed.chars().take(LEAF_CHARS).collect();
        format!("{}…", cut.trim_end())
    }
}

/// The frame of one line of a file: `<line>: <text>`, the text cut like [`leaf_name`].
pub fn line_frame(line: u32, text: &str) -> String {
    format!("{line}: {}", leaf_name(text))
}

/// Split `total` over `weights` (largest remainder): the parts sum to `total`. With no
/// positive weight, everything goes to the first part.
pub fn apportion(total: i64, weights: &[i64]) -> Vec<i64> {
    let mut out = vec![0; weights.len()];
    if weights.is_empty() || total == 0 {
        return out;
    }
    let sum: i64 = weights.iter().map(|w| (*w).max(0)).sum();
    if sum == 0 {
        out[0] = total;
        return out;
    }
    let mut rems = Vec::with_capacity(weights.len());
    let mut given = 0;
    for (i, w) in weights.iter().enumerate() {
        let num = i128::from(total) * i128::from((*w).max(0));
        out[i] = (num / i128::from(sum)) as i64;
        given += out[i];
        rems.push((num % i128::from(sum), i));
    }
    rems.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, i) in rems.into_iter().take((total - given) as usize) {
        out[i] += 1;
    }
    out
}

/// The `[start, start+n)` line weights of `text` (non-blank characters per line).
fn line_weights(text: &str) -> Vec<i64> {
    text.lines().map(|l| l.trim().chars().count() as i64).collect()
}

// ---- file layout ----

/// One item of a file: its frame chain (enclosing headings, then itself) and its tokens per
/// line. An empty chain means the file has no items: the values sit on the file frame.
#[derive(Debug, Clone)]
struct FileItem {
    id: String,
    chain: Vec<(String, i64)>,
    lines: (u32, u32),
    is_heading: bool,
    segs: Vec<(u32, i64)>,
    /// The item's raw text (the file's, for a file without items), for line frames.
    text: String,
}

/// A file as frames: its frame name and filename, and its items.
#[derive(Debug, Clone)]
struct Layout {
    name: String,
    filename: String,
    items: Vec<FileItem>,
}

impl Layout {
    /// The file's own frame at `line`.
    fn file_frame(&self, b: &mut Builder, line: i64) -> u64 {
        b.frame(&self.name, &self.filename, 1, line)
    }

    /// The item whose range contains `line`.
    fn item_at(&self, line: u32) -> Option<&FileItem> {
        self.items.iter().find(|i| !i.chain.is_empty() && i.lines.0 <= line && line <= i.lines.1)
    }

    /// Frames below the file frame for item `it`, its leaf at `line`.
    fn item_frames(&self, b: &mut Builder, it: &FileItem, line: i64) -> Vec<u64> {
        let n = it.chain.len();
        let mut out = Vec::with_capacity(n);
        for (i, (name, start)) in it.chain.iter().enumerate() {
            let at = if i + 1 == n { line } else { *start };
            out.push(b.frame(name, &self.filename, *start, at));
        }
        out
    }

    /// The full stack for a value at `line`: `parent` › file › headings › item (or the file
    /// frame at `line` when no item contains it).
    fn stack_at(&self, b: &mut Builder, parent: &[u64], line: u32) -> Vec<u64> {
        let mut s = parent.to_vec();
        match self.item_at(line).cloned() {
            Some(it) => {
                s.push(self.file_frame(b, 1));
                s.extend(self.item_frames(b, &it, i64::from(line)));
            }
            None => s.push(self.file_frame(b, i64::from(line))),
        }
        s
    }

    /// [`Layout::stack_at`] plus, when `line` is not the line its item is named by, a
    /// `<line>: <text>` frame: a dispatch's exact line (`10: model: [MODEL …`), not only the
    /// item named by its first line.
    fn stack_at_line(&self, b: &mut Builder, parent: &[u64], line: u32) -> Vec<u64> {
        let mut s = self.stack_at(b, parent, line);
        let it = self.item_at(line).or_else(|| self.items.iter().find(|i| i.chain.is_empty()));
        let Some(it) = it else { return s };
        let first = if it.chain.is_empty() { 1 } else { it.lines.0 };
        let text = it.text.lines().nth((line - first) as usize).unwrap_or("");
        // The item's own name already shows the line (its first line; a code block's first
        // command, `$ `-prefixed in a shell block).
        let bare = |t: &str| leaf_name(t.trim().trim_start_matches('$').trim_start());
        let named = it.chain.last().is_some_and(|(name, _)| line == it.lines.0 || bare(name) == bare(text));
        if !named {
            s.push(b.frame(&line_frame(line, text), &self.filename, i64::from(line), i64::from(line)));
        }
        s
    }

    /// The stack a reference on `line` hangs from: `parent` › file › the headings enclosing
    /// the line (the heading itself when the reference is in a heading).
    fn ref_parent(&self, b: &mut Builder, parent: &[u64], line: u32) -> Vec<u64> {
        let mut s = parent.to_vec();
        s.push(self.file_frame(b, 1));
        if let Some(it) = self.item_at(line).cloned() {
            let keep = if it.is_heading { it.chain.len() } else { it.chain.len() - 1 };
            let frames = self.item_frames(b, &it, i64::from(it.lines.0));
            s.extend(&frames[..keep]);
        }
        s
    }
}

/// Lay out model source `path` (or, without items, the file's lines; or one line-1 value).
fn layout(model: &SteeringModel, path: &str, filename: &str, tokens: u32, cpt: f64) -> Layout {
    let p = Path::new(path);
    let mut items = Vec::new();
    let mut headings: Vec<(String, i64)> = Vec::new();
    for it in model.items.iter().filter(|i| i.source == p && i.kind != ItemKind::Frontmatter) {
        let start = i64::from(it.lines.0);
        headings.truncate(it.section.len());
        let is_heading = it.kind == ItemKind::Heading;
        let mut chain = headings.clone();
        let name = item_name(it.kind, &it.text);
        if is_heading {
            headings.push((name.clone(), start));
        }
        chain.push((name, start));
        let mut w = line_weights(&it.text);
        let span = (it.lines.1 - it.lines.0 + 1) as usize;
        w.resize(span.max(1), 0);
        let parts = apportion(i64::from(it.tokens), &w);
        let segs = parts.into_iter().enumerate().map(|(i, t)| (it.lines.0 + i as u32, t)).collect();
        items.push(FileItem { id: it.id.clone(), chain, lines: it.lines, is_heading, segs, text: it.text.clone() });
    }
    if items.is_empty() {
        let text = if filename.is_empty() {
            None
        } else {
            std::fs::read(model.root.join(path)).ok().and_then(|b| String::from_utf8(b).ok())
        };
        let segs = match &text {
            Some(t) if !t.trim().is_empty() => {
                let tokens = if tokens > 0 { tokens } else { crate::steering::cost::tokens(t, cpt) };
                let parts = apportion(i64::from(tokens), &line_weights(t));
                parts.into_iter().enumerate().map(|(i, t)| (i as u32 + 1, t)).collect()
            }
            _ => vec![(1, i64::from(tokens))],
        };
        let text = text.unwrap_or_default();
        items.push(FileItem { id: String::new(), chain: vec![], lines: (1, u32::MAX), is_heading: false, segs, text });
    }
    Layout { name: path.to_string(), filename: filename.to_string(), items }
}

/// What a file's placement carries besides `tokens × mult`.
#[derive(Default, Clone)]
struct Extras {
    hits: Vec<(u32, String, LineHits)>,
    /// Hits from other versions on no current line.
    off: Vec<(OffLine, String, LineHits)>,
    weighted: i64,
    /// Subagent dispatches: (spot, (requested model, actual model, subagent_type),
    /// (calls, raw tokens)).
    dispatches: Vec<(DispatchAt, DispatchKey, (u64, u64))>,
    /// By how the text entered context, the versions the sessions had.
    held: BTreeMap<Entry, HeldTally>,
}

/// `mult` times a file's text entered context, split over the versions the sessions had
/// then (`tally`): `(held, times)`. With no version recorded, all as the working tree's.
fn charge_parts(mult: i64, tally: Option<&HeldTally>) -> Vec<(Held, i64)> {
    match tally.filter(|t| t.total() > 0) {
        None => vec![(Held::Current, mult)],
        Some(t) => {
            let w: Vec<i64> = t.versions.iter().map(|(_, n)| *n as i64).collect();
            t.versions.iter().zip(apportion(mult, &w)).map(|((h, _), m)| (h.clone(), m)).collect()
        }
    }
}

/// Frame of hits on lines removed since the session's version, under their heading.
pub const REMOVED_FRAME: &str = "(removed since)";
/// Frame of hits from a version of the file whose text is unknown.
pub const OLDER_FRAME: &str = "(older version)";
/// Frame of dispatches that landed on a file but on no line of it.
pub const DISPATCH_FRAME: &str = "(dispatch)";
/// Root frame of dispatches that landed nowhere.
pub const UNATTRIBUTED_DISPATCH: &str = "(unattributed dispatch)";

/// pprof colour key prefix per model family. pprof's flame graph colours a box by the
/// sha256 of its function's "package" (`^((.*/)?[\w\d_]+)(\.|::)([^/]*)$` on the name, group
/// 1; `internal/report/package.go`, `stacks.go` `pickColor`, `html/stacks.js` `makeColor`:
/// hue = (index + 1) × φ × 360°, index = first 4 bytes LE mod 2^20). Every other frame is
/// [`shield`]ed, so has no package (one hue, ≈343°, pink). These prefixes were searched for
/// hues apart from it and from each other: opus ≈265° violet, sonnet ≈206° blue, haiku ≈131°
/// green, inherit ≈50° yellow, other ≈24° orange. pprof hides the `m<N>/` part in the boxes.
pub const MODEL_COLOURS: [(&str, &str); 5] =
    [("opus", "m181"), ("sonnet", "m48"), ("haiku", "m44"), ("inherit", "m87"), ("other", "m11")];

/// The family of a model id or alias: `opus`, `sonnet`, `haiku`, `inherit` (the call set no
/// model, [`super::attrib::INHERIT`]) or `other`.
pub fn model_family(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    if m == super::attrib::INHERIT || m == "inherit" {
        return "inherit";
    }
    ["opus", "sonnet", "haiku"].into_iter().find(|f| m.contains(f)).unwrap_or("other")
}

/// `m<N>/<family>.<rest>`: a frame name pprof colours by model family and shows as
/// `<family>.<rest>` (`<rest>` alone in a narrow box). `<rest>` is [`shield`]ed, `/` too, so
/// the package stays `m<N>/<family>`.
fn model_frame(model: &str, rest: &str) -> String {
    let fam = model_family(model);
    let key = MODEL_COLOURS.iter().find(|(f, _)| *f == fam).map_or("m11", |(_, k)| k);
    format!("{key}/{fam}.{}", shield(rest).replace('/', "\u{2215}"))
}

/// The leaf frame of a dispatch whose subagent ran on `model`: `<family>.ran on <model>`.
pub fn subagent_frame(model: &str) -> String {
    model_frame(model, &format!("ran on {model}"))
}

/// The frame above it, the model the call asked for: `<family>.requested`, plus the model
/// when it is not the bare family alias; `inherit.requested (none: inherits session model)`
/// when the call set none.
pub fn requested_frame(model: &str) -> String {
    let fam = model_family(model);
    let rest = if fam == "inherit" {
        "requested (none: inherits session model)".to_string()
    } else if model.eq_ignore_ascii_case(fam) {
        "requested".to_string()
    } else {
        format!("requested {model}")
    };
    model_frame(model, &rest)
}

/// What pprof shows of a model frame: the name without its `m<N>/` colour key.
pub fn shown(name: &str) -> &str {
    match name.split_once('/') {
        Some((k, rest)) if MODEL_COLOURS.iter().any(|(_, c)| *c == k) => rest,
        _ => name,
    }
}

/// `(requested model, actual model, subagent_type)` of a dispatch sample.
type DispatchKey = (String, String, String);

/// What one sample of dispatches carries.
struct DispatchSample<'a> {
    requested: &'a str,
    model: &'a str,
    ty: &'a str,
    calls: u64,
    tokens: u64,
}

/// One dispatch sample: `dispatches` and `subagent_tokens` on
/// `stack` › `requested model:<requested>` › `subagent model:<model>`.
fn dispatch_sample(b: &mut Builder, stack: &[u64], file: &str, line: i64, d: &DispatchSample) {
    let mut s = stack.to_vec();
    s.push(b.frame_raw(&requested_frame(d.requested), file, line, line));
    s.push(b.frame_raw(&subagent_frame(d.model), file, line, line));
    let mut v = [0; N];
    v[SUBAGENT_TOKENS] = d.tokens as i64;
    v[DISPATCHES] = d.calls as i64;
    let ty = d.ty;
    let mut strs = vec![("requested_model", d.requested), ("subagent_model", d.model)];
    if !ty.is_empty() {
        strs.push(("subagent_type", ty));
    }
    b.add_values(&s, v, &strs, &[]);
}

/// Emit `lay` under `parent`: per version the sessions had (`parts`, [`charge_parts`]),
/// its lines' tokens × its times: a line it has unchanged on its current line, a line
/// changed or removed since (tokens estimated from its text at `cpt`) under its nearest
/// surviving heading's `(removed since)`, a line added since not at all. Residency spread by
/// those tokens, hot lines on their exact line.
fn emit(b: &mut Builder, parent: &[u64], lay: &Layout, parts: &[(Held, i64)], ex: &Extras, cpt: f64) {
    let segs: Vec<(usize, u32, i64)> =
        lay.items.iter().enumerate().flat_map(|(i, it)| it.segs.iter().map(move |(l, t)| (i, *l, *t))).collect();
    let mut tok = vec![0i64; segs.len()];
    let mut removed: BTreeMap<(Option<u32>, String), i64> = BTreeMap::new();
    for (h, m) in parts {
        for (k, (_, line, t)) in segs.iter().enumerate() {
            if h.has(*line) {
                tok[k] += t * m;
            }
        }
        if let Held::Mapped { removed: r, .. } = h {
            for (head, text) in r {
                *removed.entry((*head, text.clone())).or_default() += i64::from(crate::steering::cost::tokens(text, cpt)) * m;
            }
        }
    }
    removed.retain(|_, t| *t > 0);
    let mut weights: Vec<i64> = tok.iter().copied().chain(removed.values().copied()).collect();
    if weights.iter().all(|w| *w <= 0) {
        // Nothing charged (not loaded here): residency still spreads by the file's tokens.
        weights = segs.iter().map(|s| s.2).chain(removed.values().map(|_| 0)).collect();
    }
    let wc = apportion(ex.weighted, &weights);
    for (k, (i, line, _)) in segs.iter().enumerate() {
        let it = &lay.items[*i];
        let mut s = parent.to_vec();
        if it.chain.is_empty() {
            s.push(lay.file_frame(b, i64::from(*line)));
        } else {
            s.push(lay.file_frame(b, 1));
            s.extend(lay.item_frames(b, it, i64::from(*line)));
        }
        let mut v = [0; N];
        v[TOKENS] = tok[k];
        v[WEIGHTED_COST] = wc[k];
        b.add_values(&s, v, &[], &[]);
    }
    for (j, ((head, text), t)) in removed.iter().enumerate() {
        let (mut s, line) = match head {
            Some(h) => (lay.ref_parent(b, parent, *h), i64::from(*h)),
            None => ([parent, &[lay.file_frame(b, 1)]].concat(), 1),
        };
        s.push(b.frame(REMOVED_FRAME, &lay.filename, line, line));
        s.push(b.frame(&leaf_name(text), &lay.filename, line, line));
        let mut v = [0; N];
        v[TOKENS] = *t;
        v[WEIGHTED_COST] = wc[segs.len() + j];
        b.add_values(&s, v, &[], &[]);
    }
    let hits = ex.hits.iter().map(|(line, agent, h)| (lay.stack_at(b, parent, *line), agent, h)).collect::<Vec<_>>();
    let off = ex.off.iter().map(|(at, agent, h)| {
        // A removed line: a child of its nearest surviving heading, at the heading's line.
        let (mut s, name, line) = match at {
            OffLine::Removed(Some(head)) => (lay.ref_parent(b, parent, *head), REMOVED_FRAME, i64::from(*head)),
            OffLine::Removed(None) => ([parent, &[lay.file_frame(b, 1)]].concat(), REMOVED_FRAME, 1),
            OffLine::Older => ([parent, &[lay.file_frame(b, 1)]].concat(), OLDER_FRAME, 1),
        };
        s.push(b.frame(name, &lay.filename, line, line));
        (s, agent, h)
    });
    let all: Vec<_> = hits.into_iter().chain(off.collect::<Vec<_>>()).collect();
    for (at, (requested, model, ty), (calls, tokens)) in &ex.dispatches {
        let (s, line) = match at {
            DispatchAt::Line(l) => (lay.stack_at_line(b, parent, *l), i64::from(*l)),
            DispatchAt::Off(OffLine::Removed(Some(head))) => {
                let mut s = lay.ref_parent(b, parent, *head);
                s.push(b.frame(REMOVED_FRAME, &lay.filename, i64::from(*head), i64::from(*head)));
                (s, i64::from(*head))
            }
            DispatchAt::Off(o) => {
                let name = if matches!(o, OffLine::Older) { OLDER_FRAME } else { REMOVED_FRAME };
                ([parent, &[lay.file_frame(b, 1), b.frame(name, &lay.filename, 1, 1)]].concat(), 1)
            }
            DispatchAt::File => {
                ([parent, &[lay.file_frame(b, 1), b.frame(DISPATCH_FRAME, &lay.filename, 1, 1)]].concat(), 1)
            }
        };
        let d = DispatchSample { requested, model, ty, calls: *calls, tokens: *tokens };
        dispatch_sample(b, &s, &lay.filename, line, &d);
    }
    for (s, agent, h) in all {
        let mut v = [0; N];
        v[ACTIONS] = h.actions as i64;
        v[DENIALS] = h.denials as i64;
        v[ERRORS] = h.errors as i64;
        v[READS] = h.reads as i64;
        v[PROMPTS] = h.prompts as i64;
        b.add_values(&s, v, &[("agent", agent)], &[]);
    }
}

/// A 1-token marker leaf, so an unused file stays visible (narrow) in the flame graph.
fn marker(b: &mut Builder, stack: &[u64], what: &str, file: &str) {
    let m = b.frame(what, file, 1, 1);
    let mut s = stack.to_vec();
    s.push(m);
    b.add(&s, TOKENS, 1);
}

/// Unused-file markers across groups: emitted once per profile, unlabeled, for the files
/// no group used.
#[derive(Default)]
struct Markers {
    used: HashSet<String>,
    /// Path → (stack, marker name) where it was first seen unused.
    unused: BTreeMap<String, (Vec<u64>, &'static str)>,
}

impl Markers {
    fn unused(&mut self, path: &str, stack: &[u64], what: &'static str) {
        self.unused.entry(path.to_string()).or_insert_with(|| (stack.to_vec(), what));
    }

    fn used(&mut self, path: &str) {
        self.used.insert(path.to_string());
    }

    fn emit(&self, b: &mut Builder) {
        b.set_labels(&[]);
        for (path, (stack, what)) in &self.unused {
            if !self.used.contains(path) {
                marker(b, stack, what, path);
            }
        }
    }
}

// ---- groups ----

/// The sessions of one label combination, measured and attributed.
pub struct Group {
    /// `None`: the static view (no labels).
    pub labels: Option<Labels>,
    /// The group's profile.
    pub profile: Profile,
    /// The group's attribution.
    pub attrib: Attribution,
}

impl Group {
    /// The static view of `p` (or a single unlabeled group).
    pub fn unlabeled(profile: Profile) -> Self {
        Group { labels: None, profile, attrib: Attribution::default() }
    }
}

/// `(key, value)` string labels of `l`, in [`LABEL_KEYS`] order, then its `--label` pairs;
/// empty values skipped.
pub fn label_pairs(l: &Labels) -> Vec<(&str, String)> {
    let mut out: Vec<(&str, String)> = LABEL_KEYS.iter().filter_map(|k| label_value(l, k).map(|v| (*k, v))).collect();
    out.extend(l.extra.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.as_str(), v.clone())));
    out
}

/// The value of label `key` in `l`.
pub fn label_value(l: &Labels, key: &str) -> Option<String> {
    let v = match key {
        "origin" => Some(l.origin.clone()),
        "test" => l.test.clone(),
        "arm" => l.arm.clone(),
        "model" => l.model.clone(),
        "steering_hash" => l.steering_hash.clone(),
        k => l.extra.get(k).cloned(),
    };
    v.filter(|s| !s.is_empty())
}

/// Inputs shared by every group.
pub struct Inputs<'a> {
    /// The steering model.
    pub model: &'a SteeringModel,
    /// The repo's skills.
    pub skills: &'a [SkillDir],
    /// Ledger records, for `effect` (empty: no effect samples).
    pub ledger: &'a [RunRecord],
    /// `steering.chars_per_token`.
    pub cpt: f64,
    /// The repo's directory name: a `repo` label on every sample (a codebase profile's title).
    pub repo: Option<&'a str>,
}

/// State across groups.
struct State<'a> {
    inp: &'a Inputs<'a>,
    layouts: HashMap<String, Layout>,
    /// First parent (stack above the file frame) each file was placed under.
    placed: HashMap<String, Vec<u64>>,
    /// Whether any group measured loads (else the static `loaded` view is emitted once).
    any_loads_measured: bool,
    static_loaded_done: bool,
    markers: Markers,
}

impl<'a> State<'a> {
    fn layout(&mut self, path: &str, filename: &str, tokens: u32) -> Layout {
        let key = format!("{filename}\0{path}");
        let (model, cpt) = (self.inp.model, self.inp.cpt);
        self.layouts.entry(key).or_insert_with(|| layout(model, path, filename, tokens, cpt)).clone()
    }

    fn remember(&mut self, path: &str, parent: &[u64]) {
        self.placed.entry(path.to_string()).or_insert_with(|| parent.to_vec());
    }
}

/// Per-path extras of one group, taken out as files are placed (the rest go under `other`).
fn extras_of(a: &Attribution) -> BTreeMap<String, Extras> {
    let mut out: BTreeMap<String, Extras> = BTreeMap::new();
    for ((path, line, agent), h) in &a.lines {
        out.entry(path.clone()).or_default().hits.push((*line, agent.clone(), *h));
    }
    for ((path, at, agent), h) in &a.off_lines {
        out.entry(path.clone()).or_default().off.push((*at, agent.clone(), *h));
    }
    for (path, r) in &a.residency {
        let e = out.entry(path.clone()).or_default();
        e.weighted = r.weighted as i64;
    }
    for ((path, at), t) in &a.dispatches {
        let e = out.entry(path.clone()).or_default();
        for (k, v) in &t.samples {
            e.dispatches.push((*at, k.clone(), *v));
        }
    }
    for ((path, how), t) in &a.held {
        out.entry(path.clone()).or_default().held.insert(*how, t.clone());
    }
    out
}

/// Emit one group.
fn emit_group(b: &mut Builder, st: &mut State, g: &Group) {
    let inp = st.inp;
    let model = inp.model;
    let cpt = inp.cpt;
    let p = &g.profile;
    b.set_labels(&g.labels.as_ref().map(label_pairs).unwrap_or_default());
    let mut extras = extras_of(&g.attrib);
    let mut take = |path: &str| extras.remove(path).unwrap_or_default();
    let measured = p.sessions.total > 0;
    // Loads are measured only from this repo's sessions, not other projects' (`--installed`).
    let loads_measured = p.sessions.total > p.sessions.installed;

    for sd in inp.skills {
        let md = sd.skill_md.to_string_lossy().into_owned();
        let sf = b.frame(&format!("skill:{}", sd.name), &md, 1, 1);
        let use_ = p.skills.iter().find(|r| r.skill == sd.name);
        let m = use_.and_then(|r| r.measured.as_ref());
        let invocations = m.map_or(0, |m| m.invocations as i64);
        b.add(&[sf], INVOCATIONS, invocations);

        // Listing entry.
        let listing = use_.and_then(|r| r.listing_tokens).unwrap_or(0);
        if listing > 0 {
            let lf = b.frame("(listing)", &md, 1, 1);
            let n = if loads_measured { m.map_or(0, |m| m.listed_sessions as i64) } else { 1 };
            b.add(&[sf, lf], TOKENS, i64::from(listing) * n);
            if loads_measured {
                b.add(&[sf, lf], LOADS, n);
            }
        }

        // SKILL.md, injected on invoke.
        let tokens = model.source(&sd.skill_md).map_or(0, |s| s.tokens);
        let lay = st.layout(&md, &md, tokens);
        let ff = lay.file_frame(b, 1);
        let ex = take(&md);
        if measured && invocations == 0 {
            st.markers.unused(&md, &[sf, ff], "(not invoked)");
            emit(b, &[sf], &lay, &charge_parts(0, None), &ex, cpt);
        } else {
            st.markers.used(&md);
            let mult = if measured { invocations } else { 1 };
            if measured {
                b.add(&[sf, ff], LOADS, mult);
            }
            emit(b, &[sf], &lay, &charge_parts(mult, ex.held.get(&Entry::Invoke)), &ex, cpt);
        }
        let mut placed: HashMap<String, Vec<u64>> = HashMap::new();
        placed.insert(md.clone(), vec![sf]);
        st.remember(&md, &[sf]);

        // The skill's other files, opened on demand.
        let opened_rows = p.skill_files.iter().find(|f| f.skill == sd.name);
        let mut files: Vec<(String, u32)> = model
            .sources
            .iter()
            .filter(|s| s.kind == SourceKind::SkillFile && s.path.starts_with(&sd.dir) && !is_build_artifact(&s.path))
            .map(|s| (s.path.to_string_lossy().into_owned(), s.tokens))
            .collect();
        files.sort();
        let names: Vec<String> = files.iter().map(|f| f.0.clone()).collect();
        let in_skill: HashSet<&str> = names.iter().map(String::as_str).chain([md.as_str()]).collect();
        // Incoming edges per file: (from, line, n).
        let mut incoming: BTreeMap<String, Vec<(String, u32, i64)>> = BTreeMap::new();
        if measured {
            for ((from, line, to), n) in &g.attrib.edges {
                if from != to && in_skill.contains(from.as_str()) && names.contains(to) {
                    incoming.entry(to.clone()).or_default().push((from.clone(), *line, *n as i64));
                }
            }
        } else {
            for (to, (from, line)) in crate::attribute::paths::static_edges(model, sd, &names) {
                incoming.entry(to).or_default().push((from, line, 1));
            }
        }

        // Place files whose referencing files are placed first; cycles fall back to direct.
        let mut pending: Vec<(String, u32)> = files;
        while !pending.is_empty() {
            let ready = pending.iter().position(|(path, _)| {
                incoming.get(path).is_none_or(|es| es.iter().all(|(f, _, _)| placed.contains_key(f)))
            });
            let (path, tokens) = pending.remove(ready.unwrap_or(0));
            let lay = st.layout(&path, &path, tokens);
            let ex = take(&path);
            let row = opened_rows.and_then(|r| r.files.iter().find(|f| f.path == path));
            let (opens, mult) = if measured {
                let opened = row.map_or(0, |r| r.opened as i64);
                // Executing a script does not put its text in context; reading it does.
                let read = row.map_or(0, |r| {
                    r.via.iter().filter(|(k, _)| k.as_str() != "Bash-exec").map(|(_, n)| *n).sum::<usize>()
                });
                (opened, opened.min(read as i64))
            } else {
                (1, 1)
            };
            if opens == 0 {
                let ff = lay.file_frame(b, 1);
                st.markers.unused(&path, &[sf, ff], "(not opened)");
                emit(b, &[sf], &lay, &charge_parts(0, None), &ex, cpt);
                placed.insert(path.clone(), vec![sf]);
                st.remember(&path, &[sf]);
                continue;
            }
            st.markers.used(&path);
            // Parts: one per edge from a placed file, then direct.
            let edges: Vec<(String, u32, i64)> =
                incoming.get(&path).map(|es| es.iter().filter(|e| placed.contains_key(&e.0)).cloned().collect()).unwrap_or_default();
            let e_sum: i64 = edges.iter().map(|e| e.2).sum();
            let mut weights: Vec<i64> = edges.iter().map(|e| e.2).collect();
            weights.push((opens - e_sum).max(0));
            let o_parts = apportion(opens, &weights);
            let m_parts = apportion(mult, &weights);
            let primary = (0..weights.len()).max_by_key(|i| (o_parts[*i], std::cmp::Reverse(*i))).unwrap_or(0);
            for i in 0..weights.len() {
                if o_parts[i] == 0 && m_parts[i] == 0 && i != primary {
                    continue;
                }
                let parent = match edges.get(i) {
                    Some((from, line, _)) => {
                        let from_lay = st.layouts.get(&format!("{from}\0{from}")).cloned().expect("placed file has a layout");
                        let mut s = from_lay.ref_parent(b, &placed[from], *line);
                        s.push(b.frame(&format!("→ {}", rel_to(&path, &sd.dir)), from, i64::from(*line), i64::from(*line)));
                        s
                    }
                    None => vec![sf],
                };
                if measured {
                    let ff = lay.file_frame(b, 1);
                    let mut s = parent.clone();
                    s.push(ff);
                    b.add(&s, OPENS, o_parts[i]);
                }
                let none = Extras::default();
                let parts = charge_parts(m_parts[i], ex.held.get(&Entry::Read));
                emit(b, &parent, &lay, &parts, if i == primary { &ex } else { &none }, cpt);
                if i == primary {
                    placed.insert(path.clone(), parent.clone());
                    st.remember(&path, &parent);
                }
            }
        }
    }

    // Skills from outside the repo that the sessions invoked: no files, measured only.
    for r in p.skills.iter().filter(|r| !r.in_repo) {
        let Some(m) = &r.measured else { continue };
        let sf = b.frame(&format!("skill:{}", r.skill), "", 0, 0);
        let mut v = [0; N];
        v[INVOCATIONS] = m.invocations as i64;
        v[LOADS] = m.invocations as i64;
        v[TOKENS] = i64::from(m.injected_tokens.unwrap_or(0)) * m.invocations as i64;
        b.add_values(&[sf], v, &[], &[]);
    }

    // Always-loaded and on-read steering, and files the sessions loaded from outside. The
    // static `× 1` view is emitted once, and not at all when another group measured loads.
    let loaded = b.frame("loaded", "", 0, 0);
    let static_tokens = !loads_measured && !st.any_loads_measured && !st.static_loaded_done;
    if !loads_measured {
        st.static_loaded_done |= static_tokens;
    }
    for r in &p.sources {
        if r.kind.as_deref() == Some("settings") {
            continue; // never enters context as text
        }
        let filename = if r.kind.is_some() { r.source.as_str() } else { "" };
        let lay = st.layout(&r.source, filename, r.tokens);
        let ff = lay.file_frame(b, 1);
        let ex = take(&r.source);
        st.remember(&r.source, &[loaded]);
        let loads = r.measured.as_ref().map_or(0, |m| m.loads as i64);
        if loads_measured && loads == 0 {
            st.markers.unused(&r.source, &[loaded, ff], "(not loaded)");
            emit(b, &[loaded], &lay, &charge_parts(0, None), &ex, cpt);
            continue;
        }
        st.markers.used(&r.source);
        let mult = if loads_measured { loads } else { i64::from(static_tokens) };
        if loads_measured {
            b.add(&[loaded, ff], LOADS, mult);
        }
        emit(b, &[loaded], &lay, &charge_parts(mult, ex.held.get(&Entry::Load)), &ex, cpt);
    }

    // Dispatches that landed on no file.
    if !g.attrib.dispatches_unattributed.samples.is_empty() {
        let root = b.frame(UNATTRIBUTED_DISPATCH, "", 0, 0);
        for ((requested, model, ty), (calls, tokens)) in &g.attrib.dispatches_unattributed.samples {
            let d = DispatchSample { requested, model, ty, calls: *calls, tokens: *tokens };
            dispatch_sample(b, &[root], "", 0, &d);
        }
    }

    // Attributed lines of files placed nowhere above.
    let rest: Vec<(String, Extras)> = std::mem::take(&mut extras).into_iter().collect();
    if !rest.is_empty() {
        let other = b.frame("other", "", 0, 0);
        for (path, ex) in rest {
            let in_model = model.source(Path::new(&path)).is_some();
            let lay = st.layout(&path, if in_model { &path } else { "" }, 0);
            let parent = st.placed.get(&path).cloned().unwrap_or_else(|| vec![other]);
            emit(b, &parent, &lay, &charge_parts(0, None), &ex, cpt);
        }
    }
}

/// `path` relative to the skill dir, for reference frame names.
fn rel_to(path: &str, dir: &Path) -> String {
    Path::new(path).strip_prefix(dir).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned())
}

// ---- effect ----

/// The measured effect of removing one item, from `run --without` ledger records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    /// The removed item's id.
    pub item_id: String,
    /// Repo-relative test path.
    pub test: String,
    /// |as-is − variant| pass rate, percentage points (rounded).
    pub points: i64,
    /// Variant runs.
    pub n: u64,
    /// As-is runs paired with them.
    pub n_as_is: u64,
}

/// Effects of every item variant in `ledger` that has as-is runs of the same experiment
/// (same test, steering hash and model), pooled per (item, test).
pub fn effects(ledger: &[RunRecord]) -> Vec<Effect> {
    type Key = (PathBuf, String, Option<String>);
    let mut as_is: HashMap<Key, (u64, u64)> = HashMap::new();
    type Tally = (Key, u64, u64); // experiment, passed, runs
    let mut variants: BTreeMap<(String, String), Vec<Tally>> = BTreeMap::new();
    for r in ledger {
        let key = (r.test_path.clone(), r.steering_hash.clone(), r.model.clone());
        match &r.arm {
            Arm::AsIs => {
                let t = as_is.entry(key).or_default();
                t.0 += u64::from(r.passed);
                t.1 += 1;
            }
            Arm::Variant { item_id } => {
                let v = variants.entry((item_id.clone(), r.test_path.to_string_lossy().into_owned())).or_default();
                match v.iter_mut().find(|e| e.0 == key) {
                    Some(e) => {
                        e.1 += u64::from(r.passed);
                        e.2 += 1;
                    }
                    None => v.push((key, u64::from(r.passed), 1)),
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for ((item_id, test), vs) in variants {
        let (mut ap, mut an, mut vp, mut vn) = (0, 0, 0, 0);
        for (key, p, n) in vs {
            if let Some((p2, n2)) = as_is.get(&key) {
                ap += p2;
                an += n2;
                vp += p;
                vn += n;
            }
        }
        if an == 0 || vn == 0 {
            continue;
        }
        let gap = (ap as f64 / an as f64 - vp as f64 / vn as f64).abs();
        out.push(Effect { item_id, test, points: (gap * 100.0).round() as i64, n: vn, n_as_is: an });
    }
    out
}

fn emit_effects(b: &mut Builder, st: &mut State) {
    let inp = st.inp;
    for e in effects(inp.ledger) {
        let Some(item) = inp.model.item(&e.item_id) else { continue };
        let path = item.source.to_string_lossy().into_owned();
        let tokens = inp.model.source(&item.source).map_or(0, |s| s.tokens);
        let lay = st.layout(&path, &path, tokens);
        let parent = st.placed.get(&path).cloned().unwrap_or_else(|| {
            match inp.skills.iter().find(|sd| item.source.starts_with(&sd.dir)) {
                Some(sd) => vec![b.frame(&format!("skill:{}", sd.name), &sd.skill_md.to_string_lossy(), 1, 1)],
                None => vec![b.frame("loaded", "", 0, 0)],
            }
        });
        let mut s = parent;
        s.push(lay.file_frame(b, 1));
        if let Some(it) = lay.items.iter().find(|i| i.id == e.item_id).cloned() {
            s.extend(lay.item_frames(b, &it, i64::from(it.lines.0)));
        }
        b.set_labels(&[("origin", "run".to_string()), ("test", e.test.clone())]);
        let mut v = [0; N];
        v[EFFECT] = e.points;
        // A zero effect is still a measurement: keep the sample (visible with `-tags`).
        b.push(&s, v, &[], &[("n", e.n as i64, "runs"), ("n_as_is", e.n_as_is as i64, "runs")]);
    }
}

/// Build the pprof profile of `groups` (and the ledger's effects).
pub fn build_groups(groups: &[Group], inp: &Inputs) -> Builder {
    let mut b = Builder::new();
    let mut st = State {
        inp,
        layouts: HashMap::new(),
        placed: HashMap::new(),
        any_loads_measured: groups.iter().any(|g| g.profile.sessions.total > g.profile.sessions.installed),
        static_loaded_done: false,
        markers: Markers::default(),
    };
    // `--label` pairs and `repo` are the same on every group: put them on every sample, the
    // unlabeled ones (markers, effect) included, so `-tagroot` / `-tagfocus` see the whole file.
    let mut extra: Vec<(String, String)> = groups
        .iter()
        .find_map(|g| g.labels.as_ref())
        .map(|l| l.extra.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    if let Some(r) = inp.repo {
        extra.push(("repo".into(), r.to_string()));
    }
    if !extra.is_empty() {
        b.set_extra(&extra);
    }
    for g in groups {
        emit_group(&mut b, &mut st, g);
    }
    st.markers.emit(&mut b);
    emit_effects(&mut b, &mut st);
    b
}

/// Build the (unlabeled but for `repo`, effect-free) pprof profile for `p`.
pub fn build(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64, repo: Option<&str>) -> Builder {
    let inp = Inputs { model, skills, ledger: &[], cpt, repo };
    build_groups(&[Group::unlabeled(p.clone())], &inp)
}

/// The comment of a profile of `p`, with the hot-line share when given.
pub fn comment(p: &Profile, hot: Option<&HotLines>) -> String {
    if p.sessions.total == 0 {
        format!("aptitude {} profile: static view (tokens x 1); tokens are estimates", env!("CARGO_PKG_VERSION"))
    } else {
        format!(
            "aptitude {} profile: {} sessions ({} user, {} runs, {} other projects){}; tokens are estimates",
            env!("CARGO_PKG_VERSION"),
            p.sessions.total,
            p.sessions.user,
            p.sessions.runs,
            p.sessions.installed,
            hot.map(|h| format!("; hot lines: {}", h.summary())).unwrap_or_default()
        )
    }
}

/// Gzip the encoded builder.
pub fn finish(b: &mut Builder, comment: &str) -> anyhow::Result<Vec<u8>> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let raw = b.encode(comment, now);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&raw)?;
    Ok(gz.finish()?)
}

/// The gzipped profile bytes for `p` (unlabeled but for `repo`).
pub fn bytes(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64, repo: Option<&str>) -> anyhow::Result<Vec<u8>> {
    finish(&mut build(p, model, skills, cpt, repo), &comment(p, None))
}

/// The gzipped profile bytes of `groups`.
pub fn bytes_groups(groups: &[Group], inp: &Inputs, comment: &str) -> anyhow::Result<Vec<u8>> {
    finish(&mut build_groups(groups, inp), comment)
}

/// `out` with its `.pb.gz` (or last) extension replaced by `.<suffix>.pb.gz`.
pub fn sibling(out: &Path, suffix: &str) -> PathBuf {
    let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = name
        .strip_suffix(".pb.gz")
        .or_else(|| name.strip_suffix(".gz"))
        .map(str::to_string)
        .unwrap_or_else(|| out.file_stem().map_or(name.clone(), |s| s.to_string_lossy().into_owned()));
    out.with_file_name(format!("{stem}.{suffix}.pb.gz"))
}

/// A label value made safe for a file name.
pub fn file_safe(v: &str) -> String {
    let s: String = v.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    s.trim_matches('_').chars().take(60).collect()
}

/// One profile per value of group label `key` (groups without it: `none`), as
/// `(value, gzipped bytes)`, each with its own comment and session count. Effects are not
/// split.
pub fn split(groups: Vec<Group>, inp: &Inputs, key: &str) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let known = LABEL_KEYS.contains(&key) || groups.iter().any(|g| g.labels.as_ref().is_some_and(|l| l.extra.contains_key(key)));
    anyhow::ensure!(known, "--pprof-split: unknown label `{key}` (one of {}, or a --label key)", LABEL_KEYS.join(", "));
    let mut by: BTreeMap<String, Vec<Group>> = BTreeMap::new();
    for g in groups {
        let v = g.labels.as_ref().and_then(|l| label_value(l, key)).unwrap_or_else(|| "none".into());
        by.entry(v).or_default().push(g);
    }
    let no_ledger = Inputs { ledger: &[], ..*inp };
    let mut out = Vec::new();
    for (v, gs) in by {
        let sessions: u64 = gs.iter().map(|g| g.profile.sessions.total as u64).sum();
        let comment = format!(
            "aptitude {} profile: {key}={v}; {sessions} session{}; tokens are estimates",
            env!("CARGO_PKG_VERSION"),
            if sessions == 1 { "" } else { "s" }
        );
        out.push((v, bytes_groups(&gs, &no_ledger, &comment)?));
    }
    Ok(out)
}

/// Write one profile per value of group label `key` next to `out`
/// (`<stem>.<key>-<value>.pb.gz`; groups without it: `none`); see [`split`].
pub fn write_split(groups: Vec<Group>, inp: &Inputs, key: &str, out: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut written = Vec::new();
    for (v, bytes) in split(groups, inp, key)? {
        let path = sibling(out, &format!("{key}-{}", file_safe(&v)));
        std::fs::write(&path, bytes)?;
        written.push((v, path));
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::attrib::Residency;
    use crate::profile::measure::{self, Context, FileRow, SkillFiles, SkillUse};
    use crate::steering::SteeringConfig;

    /// A decoded sample: root-first `(name, file, line)` frames, values, `(key, str, num)` labels.
    type Sample = (Vec<(String, String, i64)>, Vec<i64>, Vec<(String, String, i64)>);
    type Fields = Vec<(u64, u64, Vec<u8>)>;

    fn varint_at(b: &[u8], i: &mut usize) -> u64 {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = b[*i];
            *i += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return v;
            }
            shift += 7;
        }
    }

    fn fields(b: &[u8]) -> Fields {
        let (mut out, mut i) = (Vec::new(), 0);
        while i < b.len() {
            let key = varint_at(b, &mut i);
            if key & 7 == 0 {
                out.push((key >> 3, varint_at(b, &mut i), vec![]));
            } else {
                let n = varint_at(b, &mut i) as usize;
                out.push((key >> 3, 0, b[i..i + n].to_vec()));
                i += n;
            }
        }
        out
    }

    fn num(fs: &Fields, f: u64) -> u64 {
        fs.iter().find(|x| x.0 == f).map_or(0, |x| x.1)
    }

    fn sub(fs: &Fields, f: u64) -> Vec<u8> {
        fs.iter().find(|x| x.0 == f).map(|x| x.2.clone()).unwrap_or_default()
    }

    fn packed(b: &[u8]) -> Vec<u64> {
        let (mut i, mut v) = (0, Vec::new());
        while i < b.len() {
            v.push(varint_at(b, &mut i));
        }
        v
    }

    fn decode(gz: &[u8]) -> (Vec<String>, Vec<Sample>) {
        use std::io::Read;
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(gz).read_to_end(&mut raw).unwrap();
        let top = fields(&raw);
        let strings: Vec<String> =
            top.iter().filter(|x| x.0 == 6).map(|x| String::from_utf8(x.2.clone()).unwrap()).collect();
        let msgs = |f: u64| top.iter().filter(|x| x.0 == f).map(|x| fields(&x.2)).collect::<Vec<_>>();
        let types = msgs(1).iter().map(|fs| strings[num(fs, 1) as usize].clone()).collect();
        let funcs: HashMap<u64, (String, String)> = msgs(5)
            .iter()
            .map(|fs| {
                assert_eq!(num(fs, 3), 0, "no system_name: pprof would demangle the name");
                (num(fs, 1), (plain(&strings[num(fs, 2) as usize]), strings[num(fs, 4) as usize].clone()))
            })
            .collect();
        let locs: HashMap<u64, (String, String, i64)> = msgs(4)
            .iter()
            .map(|fs| {
                let ln = fields(&sub(fs, 4));
                let (n, f) = funcs[&num(&ln, 1)].clone();
                (num(fs, 1), (n, f, num(&ln, 2) as i64))
            })
            .collect();
        let samples = msgs(2)
            .iter()
            .map(|fs| {
                let mut frames: Vec<_> = packed(&sub(fs, 1)).iter().map(|i| locs[i].clone()).collect();
                frames.reverse();
                let vals = packed(&sub(fs, 2)).into_iter().map(|v| v as i64).collect();
                let labels = fs
                    .iter()
                    .filter(|x| x.0 == 3)
                    .map(|x| {
                        let l = fields(&x.2);
                        (strings[num(&l, 1) as usize].clone(), strings[num(&l, 2) as usize].clone(), num(&l, 3) as i64)
                    })
                    .collect();
                (frames, vals, labels)
            })
            .collect();
        (types, samples)
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, c: &str| {
            let p = d.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, c).unwrap();
        };
        w("CLAUDE.md", "# Proj\n\n- Use make.\n  Always.\n");
        w(
            "skills/foo/SKILL.md",
            "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n## Refs\n\nSee `references/a.md` for details.\n\n## Run\n\nRun `scripts/run.py` first.\n",
        );
        w("skills/foo/references/a.md", "# A\n\nline one of a\nline two of a\n");
        w("skills/foo/scripts/run.py", "print(1)\nprint(2)\n");
        d
    }

    struct Fx {
        _d: tempfile::TempDir,
        model: SteeringModel,
        skills: Vec<SkillDir>,
        p: Profile,
    }

    fn fx() -> Fx {
        let d = repo();
        let root = d.path().canonicalize().unwrap();
        let model = crate::steering::build(&root, &SteeringConfig::default()).unwrap();
        let skills = crate::steering::discover::skills(&root).unwrap();
        let ctx = Context { root: &root, model: &model, skills: &skills, ledger: &[] };
        let p = measure::measure(&ctx, &[], Default::default());
        Fx { _d: d, model, skills, p }
    }

    /// `p` as if 3 invocations each read references/a.md, and CLAUDE.md loaded twice.
    fn measured(mut p: Profile) -> Profile {
        p.sessions.user = 1;
        p.sessions.total = 1;
        let row = p.skills.iter_mut().find(|r| r.skill == "foo").unwrap();
        row.measured = Some(SkillUse { listed_sessions: 1, invoked_sessions: 1, invocations: 3, ..Default::default() });
        p.skill_files = vec![SkillFiles {
            skill: "foo".into(),
            dir: "skills/foo".into(),
            invocations: 3,
            files: vec![FileRow {
                path: "skills/foo/references/a.md".into(),
                opened: 3,
                first_opened: 3,
                via: [("Read".to_string(), 3)].into_iter().collect(),
            }],
        }];
        for r in p.sources.iter_mut() {
            r.measured = Some(measure::LoadUse { loads: 2, ..Default::default() });
        }
        p
    }

    fn labels(arm: &str) -> Labels {
        Labels { origin: "run".into(), test: Some("t.aptitude.yaml".into()), arm: Some(arm.into()), ..Default::default() }
    }

    fn total(s: &[Sample], idx: usize) -> i64 {
        s.iter().map(|x| x.1[idx]).sum()
    }

    fn is_marker(s: &Sample) -> bool {
        s.0.last().is_some_and(|f| f.0.starts_with("(not "))
    }

    fn names(s: &Sample) -> Vec<&str> {
        s.0.iter().map(|f| f.0.as_str()).collect()
    }

    fn item_tokens(m: &SteeringModel, path: &str) -> i64 {
        m.items
            .iter()
            .filter(|i| i.source == Path::new(path) && i.kind != ItemKind::Frontmatter)
            .map(|i| i64::from(i.tokens))
            .sum()
    }

    #[test]
    fn apportion_sums_and_is_proportional() {
        assert_eq!(apportion(10, &[1, 1, 2]), [3, 2, 5]);
        assert_eq!(apportion(7, &[0, 0]), [7, 0]);
        assert_eq!(apportion(0, &[3]), [0]);
        assert_eq!(apportion(5, &[3, 0, 2]).iter().sum::<i64>(), 5);
    }

    #[test]
    fn line_spread_sums_to_item_tokens() {
        let f = fx();
        let (types, samples) = decode(&bytes(&f.p, &f.model, &f.skills, 4.0, None).unwrap());
        assert_eq!(types.len(), N);
        for it in f.model.items.iter().filter(|i| i.kind != ItemKind::Frontmatter) {
            let file = it.source.to_string_lossy();
            let leaf = if it.kind == ItemKind::Heading { it.text.trim().to_string() } else { leaf_name(&it.text) };
            let on: Vec<&Sample> =
                samples.iter().filter(|s| s.0.last().is_some_and(|l| l.0 == leaf && l.1 == file)).collect();
            assert_eq!(on.iter().map(|s| s.1[TOKENS]).sum::<i64>(), i64::from(it.tokens), "{}", it.id);
            for s in &on {
                let line = s.0.last().unwrap().2 as u32;
                assert!(it.lines.0 <= line && line <= it.lines.1);
            }
        }
        // A two-line bullet: two locations of one function.
        let bullet: Vec<i64> =
            samples.iter().filter(|s| s.0.last().unwrap().0 == "- Use make.").map(|s| s.0.last().unwrap().2).collect();
        assert_eq!(bullet, [3, 4]);
        // The script's tokens are spread over its lines too.
        let script: Vec<i64> = samples
            .iter()
            .filter(|s| s.0.last().unwrap().0 == "skills/foo/scripts/run.py")
            .map(|s| s.0.last().unwrap().2)
            .collect();
        assert_eq!(script, [1, 2]);
    }

    #[test]
    fn edges_split_opens_without_double_counting() {
        let f = fx();
        let p = measured(f.p.clone());
        let a_tokens = item_tokens(&f.model, "skills/foo/references/a.md");
        let mut attrib = Attribution::default();
        attrib.edges.insert(("skills/foo/SKILL.md".into(), 9, "skills/foo/references/a.md".into()), 2);
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let g = Group { labels: Some(labels("as_is")), profile: p, attrib };
        let (_, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        let a: Vec<&Sample> = s.iter().filter(|x| x.0.iter().any(|f| f.1 == "skills/foo/references/a.md")).collect();
        let opens_via = |via: bool| -> i64 {
            a.iter().filter(|x| x.0.iter().any(|f| f.0.starts_with('→')) == via).map(|x| x.1[OPENS]).sum()
        };
        assert_eq!((opens_via(true), opens_via(false)), (2, 1));
        assert_eq!(a.iter().map(|x| x.1[TOKENS]).sum::<i64>(), a_tokens * 3, "tokens × opens, once");
        let via = a.iter().find(|x| x.1[OPENS] == 2).unwrap();
        assert_eq!(
            names(via),
            ["skill:foo", "skills/foo/SKILL.md", "# Foo", "## Refs", "→ references/a.md", "skills/foo/references/a.md"]
        );
        assert_eq!(via.0[4].2, 9);
        // SKILL.md's own tokens are not duplicated by the edge: items × invocations.
        let md: i64 = s
            .iter()
            .filter(|x| x.0.last().is_some_and(|f| f.1 == "skills/foo/SKILL.md" && !["skills/foo/SKILL.md", "(listing)"].contains(&f.0.as_str())))
            .map(|x| x.1[TOKENS])
            .sum();
        assert_eq!(md, item_tokens(&f.model, "skills/foo/SKILL.md") * 3);
        // Labels on every sample of the group (unused-file markers are unlabeled).
        assert!(s.iter().filter(|x| !is_marker(x)).all(|x| x.2.iter().any(|l| l.0 == "arm" && l.1 == "as_is")));
    }

    #[test]
    fn hot_lines_reads_and_residency_land_on_lines() {
        let f = fx();
        let p = measured(f.p.clone());
        let mut attrib = Attribution::default();
        let hit = LineHits { actions: 3, denials: 1, errors: 1, reads: 0, prompts: 2 };
        attrib.lines.insert(("skills/foo/SKILL.md".into(), 13, "main".into()), hit);
        attrib.lines.insert(("CLAUDE.md".into(), 4, "subagent".into()), LineHits { reads: 2, ..Default::default() });
        attrib.residency.insert("CLAUDE.md".into(), Residency { loads: 2, weighted: 37 });
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let g = Group { labels: Some(labels("as_is")), profile: p, attrib };
        let (types, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        assert_eq!(&types[4..], ["actions", "denials", "errors", "reads", "prompts", "weighted_cost", "effect", "subagent_tokens", "dispatches"]);
        let a = s.iter().find(|x| x.1[ACTIONS] > 0).unwrap();
        assert_eq!(names(a), ["skill:foo", "skills/foo/SKILL.md", "# Foo", "## Run", "Run `scripts/run.py` first."]);
        assert_eq!(a.0.last().unwrap().2, 13);
        assert_eq!((a.1[ACTIONS], a.1[DENIALS], a.1[ERRORS], a.1[PROMPTS]), (3, 1, 1, 2));
        assert!(a.2.iter().any(|l| l.0 == "agent" && l.1 == "main"));
        let r = s.iter().find(|x| x.1[READS] > 0).unwrap();
        assert_eq!(names(r), ["loaded", "CLAUDE.md", "# Proj", "- Use make."]);
        assert_eq!((r.0[3].2, r.1[READS]), (4, 2));
        assert!(r.2.iter().any(|l| l.0 == "agent" && l.1 == "subagent"));
        assert_eq!(total(&s, WEIGHTED_COST), 37);
        assert!(s.iter().filter(|x| x.1[WEIGHTED_COST] > 0).all(|x| x.0[1].0 == "CLAUDE.md"));
        assert!(!types.iter().any(|t| t == "token_calls"));
        assert_eq!(total(&s, ACTIONS), 3);
    }

    #[test]
    fn tokens_charge_the_version_each_session_read() {
        use crate::profile::attrib::{Entry, HeldTally};
        let f = fx();
        let a = "skills/foo/references/a.md";
        // references/a.md is `# A`, ``, `line one of a`, `line two of a`. Two of the three
        // opens read a version without line 4 (added since) and with a line removed since.
        let old = Held::Mapped { lines: [1, 2, 3].into_iter().collect(), removed: vec![(Some(1), "gone line".into())] };
        let mut attrib = Attribution::default();
        attrib.held.insert((a.into(), Entry::Read), HeldTally { versions: vec![(old, 2), (Held::Current, 1)] });
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let g = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib };
        let (_, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        let at = |line: i64| -> i64 {
            s.iter()
                .filter(|x| x.0.last().is_some_and(|fr| fr.1 == a && fr.2 == line) && !names(x).contains(&REMOVED_FRAME))
                .map(|x| x.1[TOKENS])
                .sum()
        };
        let lay = layout(&f.model, a, a, 0, 4.0);
        let seg = |line: u32| lay.items.iter().flat_map(|i| &i.segs).find(|(l, _)| *l == line).map_or(0, |(_, t)| *t);
        assert!(seg(3) > 0 && seg(4) > 0);
        assert_eq!((at(3), at(4)), (seg(3) * 3, seg(4)), "line 4 only for the open that had it");
        let r = s.iter().find(|x| names(x).contains(&REMOVED_FRAME)).unwrap();
        assert_eq!(names(r), ["skill:foo", a, "# A", REMOVED_FRAME, "gone line"]);
        assert_eq!(r.0.last().unwrap().2, 1, "at its heading's line");
        assert_eq!(r.1[TOKENS], 3 * 2, "`gone line`: 3 tokens at 4 chars per token, twice");
    }

    #[test]
    fn hits_on_removed_lines_hang_under_their_heading() {
        let f = fx();
        let mut attrib = Attribution::default();
        let md = "skills/foo/SKILL.md".to_string();
        let denied = LineHits { actions: 2, denials: 2, ..Default::default() };
        attrib.off_lines.insert((md.clone(), OffLine::Removed(Some(11)), "main".into()), denied);
        attrib.off_lines.insert((md.clone(), OffLine::Older, "main".into()), LineHits { actions: 1, ..Default::default() });
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let g = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib };
        let (_, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        let r = s.iter().find(|x| x.1[DENIALS] > 0).unwrap();
        assert_eq!(names(r), ["skill:foo", "skills/foo/SKILL.md", "# Foo", "## Run", REMOVED_FRAME]);
        assert_eq!((r.0.last().unwrap().2, r.1[ACTIONS], r.1[DENIALS]), (11, 2, 2), "at the heading's line");
        let o = s.iter().find(|x| x.1[ACTIONS] == 1).unwrap();
        assert_eq!(names(o), ["skill:foo", "skills/foo/SKILL.md", OLDER_FRAME]);
        assert_eq!(total(&s, ACTIONS), 3);
    }

    #[test]
    fn dispatches_hang_a_subagent_model_leaf_under_their_line() {
        use crate::profile::attrib::{DispatchAt, DispatchTally};
        let f = fx();
        let tally = |samples: &[(&str, &str, &str, u64)]| DispatchTally {
            samples: samples.iter().map(|(r, m, t, n)| ((r.to_string(), m.to_string(), t.to_string()), (1, *n))).collect(),
            ..Default::default()
        };
        let mut attrib = Attribution::default();
        let md = "skills/foo/SKILL.md".to_string();
        attrib.dispatches.insert((md.clone(), DispatchAt::Line(13)), tally(&[("sonnet", "claude-sonnet-5-5", "general-purpose", 500)]));
        attrib.dispatches.insert(("skills/foo/references/a.md".into(), DispatchAt::File), tally(&[("(inherit)", "claude-opus-5-5", "", 70)]));
        attrib.dispatches.insert(("skills/foo/references/a.md".into(), DispatchAt::Line(4)), tally(&[("claude-haiku-5-5", "claude-haiku-5-5", "", 44)]));
        attrib.dispatches_unattributed = tally(&[("haiku", "claude-haiku-5-5", "", 9)]);
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let plain = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib: Attribution::default() };
        let g = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib };
        let (_, before) = decode(&bytes_groups(&[plain], &inp, "t").unwrap());
        let (_, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        assert_eq!(total(&s, TOKENS), total(&before, TOKENS), "tokens are untouched");
        assert_eq!(total(&s, SUBAGENT_TOKENS), 623);
        assert_eq!(total(&s, DISPATCHES), 4, "one per call");
        let at = |n: i64| s.iter().find(|x| x.1[SUBAGENT_TOKENS] == n).unwrap();
        let line = at(500);
        assert_eq!(names(line), ["skill:foo", md.as_str(), "# Foo", "## Run", "Run `scripts/run.py` first.", "m48/sonnet.requested", "m48/sonnet.ran on claude-sonnet-5-5"]);
        assert_eq!(line.0.last().unwrap().2, 13);
        assert!(line.2.iter().any(|l| l.0 == "subagent_model" && l.1 == "claude-sonnet-5-5"));
        assert!(line.2.iter().any(|l| l.0 == "requested_model" && l.1 == "sonnet"));
        assert!(line.2.iter().any(|l| l.0 == "subagent_type" && l.1 == "general-purpose"));
        assert!(line.2.iter().any(|l| l.0 == "arm" && l.1 == "as_is"), "group labels too");
        let file = at(70);
        assert_eq!(names(file).last().copied(), Some("m181/opus.ran on claude-opus-5-5"));
        assert_eq!(
            names(file)[names(file).len() - 4..][..3],
            ["skills/foo/references/a.md", DISPATCH_FRAME, "m87/inherit.requested (none: inherits session model)"]
        );
        assert!(!file.2.iter().any(|l| l.0 == "subagent_type"), "no type: no label");
        assert_eq!(names(at(9)), [UNATTRIBUTED_DISPATCH, "m44/haiku.requested", "m44/haiku.ran on claude-haiku-5-5"]);
        // Line 4 is the second line of its item: a line frame under the item names it (line
        // 13 above is its item's first line: none).
        let second = names(at(44));
        assert_eq!(
            second[second.len() - 4..],
            ["line one of a", "4: line two of a", "m44/haiku.requested claude-haiku-5-5", "m44/haiku.ran on claude-haiku-5-5"]
        );
        assert_eq!(at(44).0[second.len() - 3].2, 4);
        assert!(!LABEL_KEYS.contains(&"subagent_model"), "not a group label");
    }

    /// SHA-256 (FIPS 180-4), to recompute pprof's colour index without a dependency.
    fn sha256(msg: &[u8]) -> [u8; 32] {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
            0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
            0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
            0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
            0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
            0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
            0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] =
            [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
        let mut m = msg.to_vec();
        m.push(0x80);
        while m.len() % 64 != 56 {
            m.push(0);
        }
        m.extend_from_slice(&((msg.len() as u64) * 8).to_be_bytes());
        for block in m.chunks(64) {
            let mut w = [0u32; 64];
            for (i, c) in block.chunks(4).enumerate() {
                w[i] = u32::from_be_bytes(c.try_into().unwrap());
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let mut v = h;
            for (k, wi) in K.iter().zip(w) {
                let [a, b, c, d, e, f, g, hh] = v;
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ (!e & g);
                let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(*k).wrapping_add(wi);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
                v = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
            }
            for (x, y) in h.iter_mut().zip(v) {
                *x = x.wrapping_add(y);
            }
        }
        let mut out = [0u8; 32];
        for (i, x) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
        }
        out
    }

    /// pprof's flame-graph hue (degrees) of function `name`: its package (`package.go`
    /// `pkgRE` group 1: up to the first `.` or `::` after the last `/`, a word before it, no
    /// `/` after it) hashed as in `stacks.go` `pickColor`, turned into a hue as in
    /// `stacks.js` `makeColor`.
    fn pprof_hue(name: &str) -> f64 {
        let slash = name.rfind('/').map_or(0, |i| i + 1);
        let tail = &name[slash..];
        let word = tail.chars().take_while(|c| c.is_alphanumeric() || *c == '_').count();
        let rest = &tail[word..];
        let pkg = if word > 0 && (rest.starts_with('.') || rest.starts_with("::")) { &name[..slash + word] } else { "" };
        let h = sha256(pkg.as_bytes());
        let index = u32::from_le_bytes(h[..4].try_into().unwrap()) % 1_048_576;
        ((f64::from(index) + 1.0) * 1.618033988 * 360.0) % 360.0
    }

    #[test]
    fn sha256_matches_the_standard() {
        let hex = |b: [u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(hex(sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    /// Each model family gets its own hue, away from the one hue of every shielded frame. A
    /// change to [`MODEL_COLOURS`] or to the frame names shows up here (pprof's own colour
    /// code is reimplemented above, from its 2025 source).
    #[test]
    fn model_frames_get_distinct_pprof_hues() {
        let dist = |a: f64, b: f64| (a - b).abs().min(360.0 - (a - b).abs());
        let near = |a: f64, b: f64| dist(a, b) < 2.0;
        let ran = |model: &str| pprof_hue(&subagent_frame(model));
        assert!(near(ran("claude-opus-5-5"), 265.0), "opus violet: {}", ran("claude-opus-5-5"));
        assert!(near(ran("claude-sonnet-5-5"), 206.0), "sonnet blue");
        assert!(near(ran("claude-haiku-5-5"), 131.0), "haiku green");
        assert!(near(pprof_hue(&requested_frame("(inherit)")), 50.0), "inherit yellow");
        assert!(near(ran("gpt-x"), 24.0), "other orange");
        assert!(near(pprof_hue(&shield("skills/foo/SKILL.md")), 343.0), "every shielded frame");
        // A family's requested and ran-on frames share the hue, whatever the model text.
        for m in ["haiku", "claude-haiku-4.5", "us.anthropic/claude-haiku"] {
            assert!(near(pprof_hue(&requested_frame(m)), 131.0), "{m}");
            assert!(near(ran(m), 131.0), "{m}");
        }
        let mut hues: Vec<f64> = MODEL_COLOURS.iter().map(|(f, k)| pprof_hue(&format!("{k}/{f}.x"))).collect();
        hues.push(pprof_hue(""));
        for (i, a) in hues.iter().enumerate() {
            for b in &hues[i + 1..] {
                assert!(dist(*a, *b) > 20.0, "{hues:?}");
            }
        }
    }

    #[test]
    fn model_frame_names_read_as_family_and_role() {
        assert_eq!(model_family("claude-opus-5-5"), "opus");
        assert_eq!(model_family("(inherit)"), "inherit");
        assert_eq!(model_family("(no subagent log)"), "other");
        assert_eq!(requested_frame("opus"), "m181/opus.requested");
        assert_eq!(shown(&requested_frame("claude-sonnet-5-5")), "sonnet.requested claude-sonnet-5-5");
        assert_eq!(shown(&subagent_frame("claude-haiku-4.5")), "haiku.ran on claude-haiku-4\u{2024}5");
        assert_eq!(shown(&requested_frame("(inherit)")), "inherit.requested (none: inherits session model)");
        assert_eq!(shown("skill:foo"), "skill:foo");
    }

    #[test]
    fn extra_labels_go_on_every_sample_and_split() {
        let f = fx();
        let mut l = labels("as_is");
        l.extra.insert("variant".into(), "before".into());
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let g = Group { labels: Some(l.clone()), profile: measured(f.p.clone()), attrib: Attribution::default() };
        let (_, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        assert!(!s.is_empty());
        let once = |x: &Sample| x.2.iter().filter(|l| l.0 == "variant" && l.1 == "before").count() == 1;
        assert!(s.iter().all(once), "every sample, markers too, once");
        assert_eq!(label_value(&l, "variant").as_deref(), Some("before"));
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("p.pb.gz");
        let g = Group { labels: Some(l), profile: measured(f.p.clone()), attrib: Attribution::default() };
        let w = write_split(vec![g], &inp, "variant", &out).unwrap();
        assert_eq!(w.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["before"]);
        let g = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib: Attribution::default() };
        assert!(write_split(vec![g], &inp, "nope", &out).is_err());
    }

    fn rec(arm: Arm, passed: bool, hash: &str) -> RunRecord {
        RunRecord {
            v: 2,
            ts: 0,
            source: "run".into(),
            test_path: "t.aptitude.yaml".into(),
            test_name: "t".into(),
            arm,
            steering_hash: hash.into(),
            model: None,
            session_log: None,
            passed,
            assertions: vec![],
            skill_invoked: None,
            skills_invoked: vec![],
            tokens: None,
            usage: None,
            input_hash: None,
            inputs: None,
            facts: None,
        }
    }

    #[test]
    fn effect_from_ledger_on_the_item() {
        let f = fx();
        let item = f.model.items.iter().find(|i| i.text.starts_with("Run `scripts")).unwrap().id.clone();
        let v = || Arm::Variant { item_id: item.clone() };
        let ledger = vec![
            rec(Arm::AsIs, true, "h1"),
            rec(Arm::AsIs, true, "h1"),
            rec(Arm::AsIs, true, "h1"),
            rec(Arm::AsIs, false, "h1"),
            rec(v(), true, "h1"),
            rec(v(), false, "h1"),
            // Another experiment without as-is runs: not paired.
            rec(v(), false, "h2"),
            rec(Arm::Variant { item_id: "nowhere#x/00000000".into() }, true, "h1"),
        ];
        let e = effects(&ledger);
        let mine = e.iter().find(|x| x.item_id == item).unwrap();
        assert_eq!((mine.points, mine.n, mine.n_as_is), (25, 2, 4));
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &ledger, cpt: 4.0, repo: None };
        let (_, s) = decode(&bytes_groups(&[Group::unlabeled(f.p.clone())], &inp, "t").unwrap());
        let on: Vec<&Sample> = s.iter().filter(|x| x.1[EFFECT] != 0).collect();
        assert_eq!(on.len(), 1, "only tested items that exist");
        assert_eq!(names(on[0]).last().copied(), Some("Run `scripts/run.py` first."));
        assert_eq!(on[0].1[EFFECT], 25);
        assert!(on[0].2.contains(&("n".into(), String::new(), 2)));
        assert!(on[0].2.contains(&("test".into(), "t.aptitude.yaml".into(), 0)));
    }

    #[test]
    fn split_writes_one_file_per_label_value() {
        let f = fx();
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let gs: Vec<Group> = ["as_is", "without_context", "variant"]
            .iter()
            .map(|a| Group { labels: Some(labels(a)), profile: measured(f.p.clone()), attrib: Attribution::default() })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.pb.gz");
        let w = write_split(gs, &inp, "arm", &out).unwrap();
        assert_eq!(w.len(), 3);
        for (v, p) in &w {
            assert_eq!(p.file_name().unwrap().to_string_lossy(), format!("out.arm-{v}.pb.gz"));
            let (_, s) = decode(&std::fs::read(p).unwrap());
            assert!(s.iter().filter(|x| !is_marker(x)).all(|x| x.2.iter().any(|l| l.0 == "arm" && &l.1 == v)));
        }
        assert!(write_split(vec![], &inp, "nope", &out).is_err());
        assert_eq!(sibling(Path::new("a/p.pb.gz"), "base"), Path::new("a/p.base.pb.gz"));
        assert_eq!(sibling(Path::new("p.prof"), "static"), Path::new("p.static.pb.gz"));
    }

    /// A shielded name back to plain text.
    fn plain(s: &str) -> String {
        s.replace('\u{2024}', ".").replace('\u{2236}', ":").replace('\u{2215}', "/")
    }

    /// Every function name in `gz`, as encoded.
    fn raw_names(gz: &[u8]) -> Vec<String> {
        use std::io::Read;
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(gz).read_to_end(&mut raw).unwrap();
        let top = fields(&raw);
        let strings: Vec<String> =
            top.iter().filter(|x| x.0 == 6).map(|x| String::from_utf8(x.2.clone()).unwrap()).collect();
        top.iter().filter(|x| x.0 == 5).map(|x| strings[num(&fields(&x.2), 2) as usize].clone()).collect()
    }

    #[test]
    fn names_survive_pprof_shortening() {
        // pprof's ShortenFunctionName / suffix split fire on `.`, `::` and `/v2/`.
        assert_eq!(shield("skills/foo/SKILL.md"), "skills/foo/SKILL\u{2024}md");
        assert_eq!(shield("a::b"), "a\u{2236}\u{2236}b");
        assert_eq!(shield("api/v2/x and v1. /v/x"), "api\u{2215}v2/x and v1\u{2024} /v/x");
        assert_eq!(plain(&shield("→ references/x.md")), "→ references/x.md");
        let f = fx();
        let gz = bytes(&f.p, &f.model, &f.skills, 4.0, None).unwrap();
        let names = raw_names(&gz);
        assert!(names.iter().any(|n| n == "skills/foo/SKILL\u{2024}md"), "{names:?}");
        assert!(names.iter().all(|n| !n.contains('.') && !n.contains("::")), "{names:?}");
        // The filename stays the real path, for the source view.
        let (_, s) = decode(&gz);
        assert!(s.iter().any(|x| x.0.iter().any(|f| f.1 == "skills/foo/SKILL.md")));
    }

    #[test]
    fn code_blocks_are_named_by_their_first_command() {
        let c = |t: &str| item_name(ItemKind::Code, t);
        assert_eq!(c("```bash\n# check it\n\nclaude plugin details local-routine\n```"), "$ claude plugin details local-routine");
        assert_eq!(c("```console\n$ make check\n```"), "$ make check");
        assert_eq!(c("```python\n# setup\nimport os\n```"), "import os");
        assert_eq!(c("```\n— added by assistant\n```"), "— added by assistant");
        assert_eq!(c("```bash\n# only a comment\n```"), "# only a comment");
        assert_eq!(c("```yaml\n```"), "```yaml");
        assert_eq!(c("    indented code"), "indented code");
        assert_eq!(c(&format!("```sh\n{}\n```", "x".repeat(80))).chars().count(), LEAF_CHARS + 1);
        assert_eq!(item_name(ItemKind::Table, "| a | b |\n|---|---|\n| 1 | 2 |"), "| a | b |");
        assert_eq!(item_name(ItemKind::Heading, "## Run  \n"), "## Run");
    }

    #[test]
    fn unused_markers_once_per_profile_and_only_when_unused_everywhere() {
        let f = fx();
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        // scripts/run.py has no row: never opened, in every group.
        let gs: Vec<Group> = ["as_is", "without_context", "variant"]
            .iter()
            .map(|a| Group { labels: Some(labels(a)), profile: measured(f.p.clone()), attrib: Attribution::default() })
            .collect();
        let (_, s) = decode(&bytes_groups(&gs, &inp, "t").unwrap());
        let markers: Vec<&Sample> = s.iter().filter(|x| is_marker(x)).collect();
        assert_eq!(markers.len(), 1, "one marker, not one per group");
        assert_eq!(names(markers[0]), ["skill:foo", "skills/foo/scripts/run.py", "(not opened)"]);
        assert_eq!(markers[0].1[TOKENS], 1);
        assert!(markers[0].2.is_empty(), "unlabeled");
        // Opened in one group: no marker at all.
        let mut opened = measured(f.p.clone());
        opened.skill_files[0].files.push(FileRow {
            path: "skills/foo/scripts/run.py".into(),
            opened: 1,
            first_opened: 0,
            via: [("Read".to_string(), 1)].into_iter().collect(),
        });
        let mut gs = gs;
        gs[1].profile = opened;
        let (_, s) = decode(&bytes_groups(&gs, &inp, "t").unwrap());
        assert!(!s.iter().any(is_marker));
    }

    #[test]
    fn comment_carries_the_hot_line_share() {
        let f = fx();
        assert!(!comment(&f.p, None).contains("hot lines"));
        let p = measured(f.p.clone());
        let a = Attribution { considered: 112, unattributed: 50, ties: 15, ..Default::default() };
        let h = HotLines::of(&a);
        assert_eq!((h.traced, h.ties, h.no_match), (62, 15, 35));
        let line = "hot lines: 62 of 112 tool calls traced to a steering line (15 ties, 35 no match)";
        assert!(comment(&p, Some(&h)).contains(line));
        // Not in the text report: the findings carry what it measures.
        assert!(!super::super::render::text(&p, None).contains("hot lines"));
    }

    /// `go tool pprof` reads the labels and sample types. Skipped (with a note) without Go.
    #[test]
    fn go_tool_pprof_reads_it() {
        let go_ok = std::process::Command::new("go").arg("version").output().is_ok_and(|o| o.status.success());
        if !go_ok {
            eprintln!("go_tool_pprof_reads_it: skipped, `go version` does not run");
            return;
        }
        let f = fx();
        let mut attrib = Attribution::default();
        attrib.lines.insert(("CLAUDE.md".into(), 3, "main".into()), LineHits { reads: 5, ..Default::default() });
        let gs = vec![Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib }];
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0, repo: None };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("p.pb.gz");
        std::fs::write(&out, bytes_groups(&gs, &inp, "t").unwrap()).unwrap();
        let go = |args: &[&str]| {
            let o = std::process::Command::new("go").args(["tool", "pprof"]).args(args).arg(&out).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        assert!(go(&["-tags"]).contains("as_is"));
        // Names print intact (the `.` is a look-alike) and a regexp `.` still matches it.
        assert!(go(&["-top", "-sample_index=reads"]).contains("- Use make\u{2024}"));
        assert!(go(&["-top", "-focus=Use make.$", "-sample_index=reads"]).contains("Use make"));
        // The documented per-line recipe: the items of one file.
        let list = go(&["-list", ".", "-show=skills/foo/SKILL\\.md$"]);
        assert!(list.contains("ROUTINE") && list.contains("in skills/foo/SKILL.md"), "{list}");
        assert!(!list.contains("in CLAUDE.md"), "{list}");
        assert!(go(&["-top", "-tagfocus=arm=as_is"]).contains("tokens"));
        assert!(go(&["-raw"]).contains("effect/percent"));
        assert!(!go(&["-top", "-tagignore=origin=run"]).contains("Use make"));
        assert!(go(&["-traces", "-sample_index=reads", "-tagleaf=agent"]).contains("main"));
        let rooted = go(&["-traces", "-tagroot=origin,test"]);
        // Pseudo frames named by the values, root last in `-traces`: test above origin.
        let lines: Vec<&str> = rooted.lines().map(str::trim).collect();
        assert!(lines.windows(2).any(|w| w == ["t.aptitude.yaml", "run"]), "{rooted}");
    }
}
