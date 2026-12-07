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
//! group they come from (`origin`, `test`, `arm`, `model`, `steering_hash`), `agent` on hot
//! lines, `requested_model` / `subagent_model` / `subagent_type` on `dispatches` and
//! `subagent_tokens`, and `n` / `n_as_is` (num)
//! on `effect`.
//!
//! A subagent dispatch (`Agent`/`Task` call of the main session) hangs
//! `requested model:<model or (inherit)>` › `subagent model:<id>` (the model its subagent
//! ran on) under the line that set it up, or under `<file>` › `(dispatch)` when it landed on
//! a file but no line; dispatches that landed nowhere under `(unattributed dispatch)`. Its
//! values are `dispatches` (1 per call) and `subagent_tokens`; `tokens` is untouched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::attrib::{Attribution, DispatchAt, Labels, LineHits, OffLine};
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
        let name = shield(name);
        let name = name.as_str();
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

    /// The string labels every following sample carries (until the next call).
    pub fn set_labels(&mut self, labels: &[(&str, String)]) {
        self.labels = labels.iter().map(|(k, v)| (self.s(k), self.s(v), 0, 0)).collect();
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

    /// The encoded (uncompressed) `Profile` message.
    pub fn encode(&mut self, comment: &str, time_nanos: i64) -> Vec<u8> {
        let st: Vec<(i64, i64)> = SAMPLE_TYPES.iter().map(|(t, u)| (self.s(t), self.s(u))).collect();
        let comment_idx = self.s(comment);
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
        items.push(FileItem { id: it.id.clone(), chain, lines: it.lines, is_heading, segs });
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
        items.push(FileItem { id: String::new(), chain: vec![], lines: (1, u32::MAX), is_heading: false, segs });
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
}

/// Frame of hits on lines removed since the session's version, under their heading.
pub const REMOVED_FRAME: &str = "(removed since)";
/// Frame of hits from a version of the file whose text is unknown.
pub const OLDER_FRAME: &str = "(older version)";
/// Frame of dispatches that landed on a file but on no line of it.
pub const DISPATCH_FRAME: &str = "(dispatch)";
/// Root frame of dispatches that landed nowhere.
pub const UNATTRIBUTED_DISPATCH: &str = "(unattributed dispatch)";

/// The leaf frame of a dispatch whose subagent ran on `model`.
pub fn subagent_frame(model: &str) -> String {
    format!("subagent model:{model}")
}

/// The frame above it: the model the call asked for (`(inherit)` when it set none).
pub fn requested_frame(model: &str) -> String {
    format!("requested model:{model}")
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
    s.push(b.frame(&requested_frame(d.requested), file, line, line));
    s.push(b.frame(&subagent_frame(d.model), file, line, line));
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

/// Emit `lay` under `parent`: tokens × `mult` per line, residency spread by tokens, hot
/// lines on their exact line.
fn emit(b: &mut Builder, parent: &[u64], lay: &Layout, mult: i64, ex: &Extras) {
    let segs: Vec<(usize, u32, i64)> =
        lay.items.iter().enumerate().flat_map(|(i, it)| it.segs.iter().map(move |(l, t)| (i, *l, *t))).collect();
    let weights: Vec<i64> = segs.iter().map(|s| s.2).collect();
    let wc = apportion(ex.weighted, &weights);
    for (k, (i, line, tok)) in segs.iter().enumerate() {
        let it = &lay.items[*i];
        let mut s = parent.to_vec();
        if it.chain.is_empty() {
            s.push(lay.file_frame(b, i64::from(*line)));
        } else {
            s.push(lay.file_frame(b, 1));
            s.extend(lay.item_frames(b, it, i64::from(*line)));
        }
        let mut v = [0; N];
        v[TOKENS] = tok * mult;
        v[WEIGHTED_COST] = wc[k];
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
            DispatchAt::Line(l) => (lay.stack_at(b, parent, *l), i64::from(*l)),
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

/// `(key, value)` string labels of `l`, in [`LABEL_KEYS`] order; empty values skipped.
pub fn label_pairs(l: &Labels) -> Vec<(&'static str, String)> {
    LABEL_KEYS.iter().filter_map(|k| label_value(l, k).map(|v| (*k, v))).collect()
}

/// The value of label `key` in `l`.
pub fn label_value(l: &Labels, key: &str) -> Option<String> {
    let v = match key {
        "origin" => Some(l.origin.clone()),
        "test" => l.test.clone(),
        "arm" => l.arm.clone(),
        "model" => l.model.clone(),
        "steering_hash" => l.steering_hash.clone(),
        _ => None,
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
    out
}

/// Emit one group.
fn emit_group(b: &mut Builder, st: &mut State, g: &Group) {
    let inp = st.inp;
    let model = inp.model;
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
            emit(b, &[sf], &lay, 0, &ex);
        } else {
            st.markers.used(&md);
            let mult = if measured { invocations } else { 1 };
            if measured {
                b.add(&[sf, ff], LOADS, mult);
            }
            emit(b, &[sf], &lay, mult, &ex);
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
                emit(b, &[sf], &lay, 0, &ex);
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
                emit(b, &parent, &lay, m_parts[i], if i == primary { &ex } else { &none });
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
            emit(b, &[loaded], &lay, 0, &ex);
            continue;
        }
        st.markers.used(&r.source);
        let mult = if loads_measured { loads } else { i64::from(static_tokens) };
        if loads_measured {
            b.add(&[loaded, ff], LOADS, mult);
        }
        emit(b, &[loaded], &lay, mult, &ex);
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
            emit(b, &parent, &lay, 0, &ex);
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
    for g in groups {
        emit_group(&mut b, &mut st, g);
    }
    st.markers.emit(&mut b);
    emit_effects(&mut b, &mut st);
    b
}

/// Build the (unlabeled, effect-free) pprof profile for `p`.
pub fn build(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64) -> Builder {
    let inp = Inputs { model, skills, ledger: &[], cpt };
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

/// The gzipped profile bytes for `p` (unlabeled).
pub fn bytes(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64) -> anyhow::Result<Vec<u8>> {
    finish(&mut build(p, model, skills, cpt), &comment(p, None))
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
fn file_safe(v: &str) -> String {
    let s: String = v.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    s.trim_matches('_').chars().take(60).collect()
}

/// Write one profile per value of group label `key` next to `out`
/// (`<stem>.<key>-<value>.pb.gz`; groups without it: `none`). Effects are not split.
pub fn write_split(groups: Vec<Group>, inp: &Inputs, key: &str, out: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    anyhow::ensure!(LABEL_KEYS.contains(&key), "--pprof-split: unknown label `{key}` (one of {})", LABEL_KEYS.join(", "));
    let mut by: BTreeMap<String, Vec<Group>> = BTreeMap::new();
    for g in groups {
        let v = g.labels.as_ref().and_then(|l| label_value(l, key)).unwrap_or_else(|| "none".into());
        by.entry(v).or_default().push(g);
    }
    let no_ledger = Inputs { model: inp.model, skills: inp.skills, ledger: &[], cpt: inp.cpt };
    let mut written = Vec::new();
    for (v, gs) in by {
        let path = sibling(out, &format!("{key}-{}", file_safe(&v)));
        let comment = format!("aptitude {} profile: {key}={v}; tokens are estimates", env!("CARGO_PKG_VERSION"));
        std::fs::write(&path, bytes_groups(&gs, &no_ledger, &comment)?)?;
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
        let (types, samples) = decode(&bytes(&f.p, &f.model, &f.skills, 4.0).unwrap());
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
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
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
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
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
    fn hits_on_removed_lines_hang_under_their_heading() {
        let f = fx();
        let mut attrib = Attribution::default();
        let md = "skills/foo/SKILL.md".to_string();
        let denied = LineHits { actions: 2, denials: 2, ..Default::default() };
        attrib.off_lines.insert((md.clone(), OffLine::Removed(Some(11)), "main".into()), denied);
        attrib.off_lines.insert((md.clone(), OffLine::Older, "main".into()), LineHits { actions: 1, ..Default::default() });
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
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
        attrib.dispatches_unattributed = tally(&[("haiku", "claude-haiku-5-5", "", 9)]);
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
        let plain = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib: Attribution::default() };
        let g = Group { labels: Some(labels("as_is")), profile: measured(f.p.clone()), attrib };
        let (_, before) = decode(&bytes_groups(&[plain], &inp, "t").unwrap());
        let (_, s) = decode(&bytes_groups(&[g], &inp, "t").unwrap());
        assert_eq!(total(&s, TOKENS), total(&before, TOKENS), "tokens are untouched");
        assert_eq!(total(&s, SUBAGENT_TOKENS), 579);
        assert_eq!(total(&s, DISPATCHES), 3, "one per call");
        let at = |n: i64| s.iter().find(|x| x.1[SUBAGENT_TOKENS] == n).unwrap();
        let line = at(500);
        assert_eq!(names(line), ["skill:foo", md.as_str(), "# Foo", "## Run", "Run `scripts/run.py` first.", "requested model:sonnet", "subagent model:claude-sonnet-5-5"]);
        assert_eq!(line.0.last().unwrap().2, 13);
        assert!(line.2.iter().any(|l| l.0 == "subagent_model" && l.1 == "claude-sonnet-5-5"));
        assert!(line.2.iter().any(|l| l.0 == "requested_model" && l.1 == "sonnet"));
        assert!(line.2.iter().any(|l| l.0 == "subagent_type" && l.1 == "general-purpose"));
        assert!(line.2.iter().any(|l| l.0 == "arm" && l.1 == "as_is"), "group labels too");
        let file = at(70);
        assert_eq!(names(file).last().copied(), Some("subagent model:claude-opus-5-5"));
        assert_eq!(names(file)[names(file).len() - 4..][..3], ["skills/foo/references/a.md", DISPATCH_FRAME, "requested model:(inherit)"]);
        assert!(!file.2.iter().any(|l| l.0 == "subagent_type"), "no type: no label");
        assert_eq!(names(at(9)), [UNATTRIBUTED_DISPATCH, "requested model:haiku", "subagent model:claude-haiku-5-5"]);
        assert!(!LABEL_KEYS.contains(&"subagent_model"), "not a group label");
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
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &ledger, cpt: 4.0 };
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
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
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
        let gz = bytes(&f.p, &f.model, &f.skills, 4.0).unwrap();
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
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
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
        let inp = Inputs { model: &f.model, skills: &f.skills, ledger: &[], cpt: 4.0 };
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
