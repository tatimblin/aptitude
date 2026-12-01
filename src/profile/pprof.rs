//! `profile --pprof`: the profile as a pprof `Profile` (gzipped protobuf, `profile.proto`),
//! hand-encoded, for `go tool pprof -http=: profile.pb.gz`.
//!
//! Stacks go into the markdown the way pprof stacks go into functions, root first:
//! - `skill:<name>` › `<file>` (SKILL.md, references/x.md, scripts/y.py) › one frame per
//!   heading on the path to the item (`# Title` › `## Section` › `### Sub`) › the item;
//! - `skill:<name>` › `(listing)`: the skill's listing entry (name + description);
//! - `loaded` › `<file>` › headings › item: CLAUDE.md, rules, AGENTS.md and the other files
//!   the sessions loaded.
//!
//! Headings and items come from the steering model (each item has its `section` path and
//! `lines`). Heading frames are named by the heading line (`## Section`), items by their
//! first ~50 characters; every frame of a repo file has `filename` = the repo-relative path
//! and `line` = the heading's or item's line, so `go tool pprof -list` and the source view
//! (run from the repo root) put the values on the markdown lines.
//!
//! Sample types (every sample carries all four; unused ones are zero):
//! - `tokens` (default): item tokens × times the file entered context: loads for loaded
//!   files, invocations for SKILL.md, opens (not script executions) for skill files, sessions
//!   listing the skill for `(listing)`. Where nothing was measured (the static view, or
//!   loaded files when only `--installed` sessions were read) the multiplier is 1, so the
//!   flame graph still shows where the cost sits;
//! - `invocations`: Skill calls, on the `skill:<name>` frame;
//! - `opens`: invocations whose turn opened the file, on the file frame;
//! - `loads`: times a loaded file entered context, SKILL.md was injected, or the listing
//!   was shown.
//!
//! With measurements, a file never opened (or loaded, or a skill never invoked) still
//! appears, as a 1-token `(not opened)` / `(not loaded)` / `(not invoked)` leaf.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use super::measure::{is_build_artifact, Profile};
use crate::steering::{ItemKind, SkillDir, SourceKind, SteeringModel};

/// Sample type indices, in the order they are declared.
pub const TOKENS: usize = 0;
/// `invocations`.
pub const INVOCATIONS: usize = 1;
/// `opens`.
pub const OPENS: usize = 2;
/// `loads`.
pub const LOADS: usize = 3;
const N: usize = 4;

/// `(type, unit)` of each sample value, by index.
pub const SAMPLE_TYPES: [(&str, &str); N] =
    [("tokens", "tokens"), ("invocations", "count"), ("opens", "count"), ("loads", "count")];

/// Characters of an item's text in its frame name.
const LEAF_CHARS: usize = 50;

/// An in-memory pprof profile being built.
#[derive(Default)]
pub struct Builder {
    strings: Vec<String>,
    str_idx: HashMap<String, i64>,
    functions: Vec<(u64, i64, i64, i64)>, // id, name, filename, start_line
    fn_idx: HashMap<(String, String, i64), u64>,
    locations: Vec<(u64, u64, i64)>, // id, function id, line
    loc_idx: HashMap<(u64, i64), u64>,
    samples: Vec<(Vec<u64>, [i64; N])>,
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

    /// The location of function (`name`, `filename`, `start_line`) at `line`.
    pub fn frame(&mut self, name: &str, filename: &str, start_line: i64, line: i64) -> u64 {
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

    /// Add `v` of sample type `idx` on `stack` (root first). Zero values are dropped.
    pub fn add(&mut self, stack: &[u64], idx: usize, v: i64) {
        if v == 0 {
            return;
        }
        let mut values = [0; N];
        values[idx] = v;
        let mut leaf_first = stack.to_vec();
        leaf_first.reverse();
        self.samples.push((leaf_first, values));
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
        for (locs, vals) in &self.samples {
            let mut m = Vec::new();
            field_packed(&mut m, 1, locs.iter().copied());
            field_packed(&mut m, 2, vals.iter().map(|v| *v as u64));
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
            field_varint(&mut m, 3, *name as u64);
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

    /// Number of samples so far.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// No samples yet.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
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

/// Add the items of model source `path` under `prefix`: one frame per enclosing heading,
/// then the item; `tokens` = item tokens × `mult`. Heading items carry their own tokens on
/// their heading frame. Returns `false` if the source has no items (frontmatter aside).
fn items(b: &mut Builder, model: &SteeringModel, prefix: &[u64], path: &Path, mult: i64) -> bool {
    let file = path.to_string_lossy().into_owned();
    let mut headings: Vec<u64> = Vec::new();
    let mut any = false;
    for it in model.items.iter().filter(|i| i.source == path && i.kind != ItemKind::Frontmatter) {
        any = true;
        let line = i64::from(it.lines.0);
        headings.truncate(it.section.len());
        let mut stack = prefix.to_vec();
        if it.kind == ItemKind::Heading {
            let name = it.text.lines().next().unwrap_or("").trim().to_string();
            headings.push(b.frame(&name, &file, line, line));
            stack.extend(&headings);
        } else {
            stack.extend(&headings);
            stack.push(b.frame(&leaf_name(&it.text), &file, line, line));
        }
        b.add(&stack, TOKENS, i64::from(it.tokens) * mult);
    }
    any
}

/// Add a file's tokens: its items (see [`items`]), or the whole file on the file frame when
/// the model has no items for it (scripts, files outside the repo).
fn file_tokens(b: &mut Builder, model: &SteeringModel, stack: &[u64], path: &str, tokens: u32, mult: i64) {
    if !items(b, model, stack, Path::new(path), mult) {
        b.add(stack, TOKENS, i64::from(tokens) * mult);
    }
}

/// A 1-token marker leaf, so an unused file stays visible (narrow) in the flame graph.
fn marker(b: &mut Builder, stack: &[u64], what: &str, file: &str) {
    let m = b.frame(what, file, 1, 1);
    let mut s = stack.to_vec();
    s.push(m);
    b.add(&s, TOKENS, 1);
}

/// Build the pprof profile for `p`.
pub fn build(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64) -> Builder {
    let mut b = Builder::new();
    let measured = p.sessions.total > 0;
    // Loads are measured only from this repo's sessions, not other projects' (`--installed`).
    let loads_measured = p.sessions.total > p.sessions.installed;

    // Skills of the repo.
    for sd in skills {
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
        let ff = b.frame(&md, &md, 1, 1);
        if measured && invocations == 0 {
            marker(&mut b, &[sf, ff], "(not invoked)", &md);
        } else {
            let mult = if measured { invocations } else { 1 };
            if measured {
                b.add(&[sf, ff], LOADS, mult);
            }
            let tokens = model.source(&sd.skill_md).map_or(0, |s| s.tokens);
            file_tokens(&mut b, model, &[sf, ff], &md, tokens, mult);
        }

        // The skill's other files, opened on demand.
        let opened_rows = p.skill_files.iter().find(|f| f.skill == sd.name);
        let mut files: Vec<_> = model
            .sources
            .iter()
            .filter(|s| s.kind == SourceKind::SkillFile && s.path.starts_with(&sd.dir) && !is_build_artifact(&s.path))
            .collect();
        files.sort_by(|a, c| a.path.cmp(&c.path));
        for src in files {
            let path = src.path.to_string_lossy().into_owned();
            // The model counts only markdown; a script read into context costs its text.
            let tokens = if src.tokens > 0 {
                src.tokens
            } else {
                std::fs::read(model.root.join(&src.path))
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .map_or(0, |t| crate::steering::cost::tokens(&t, cpt))
            };
            let src = crate::steering::Source { tokens, ..src.clone() };
            let ff = b.frame(&path, &path, 1, 1);
            let row = opened_rows.and_then(|r| r.files.iter().find(|f| f.path == path));
            let opened = row.map_or(0, |r| r.opened as i64);
            if !measured {
                file_tokens(&mut b, model, &[sf, ff], &path, src.tokens, 1);
                continue;
            }
            if opened == 0 {
                marker(&mut b, &[sf, ff], "(not opened)", &path);
                continue;
            }
            b.add(&[sf, ff], OPENS, opened);
            // Executing a script does not put its text in context; reading it does.
            let read = row.map_or(0, |r| r.via.iter().filter(|(k, _)| k.as_str() != "Bash-exec").map(|(_, n)| *n).sum::<usize>());
            let mult = opened.min(read as i64);
            if mult > 0 {
                file_tokens(&mut b, model, &[sf, ff], &path, src.tokens, mult);
            }
        }
    }

    // Skills from outside the repo that the sessions invoked: no files, measured only.
    for r in p.skills.iter().filter(|r| !r.in_repo) {
        let Some(m) = &r.measured else { continue };
        let sf = b.frame(&format!("skill:{}", r.skill), "", 0, 0);
        b.add(&[sf], INVOCATIONS, m.invocations as i64);
        b.add(&[sf], LOADS, m.invocations as i64);
        b.add(&[sf], TOKENS, i64::from(m.injected_tokens.unwrap_or(0)) * m.invocations as i64);
    }

    // Always-loaded and on-read steering, and files the sessions loaded from outside.
    let loaded = b.frame("loaded", "", 0, 0);
    for r in &p.sources {
        if r.kind.as_deref() == Some("settings") {
            continue; // never enters context as text
        }
        let ff = b.frame(&r.source, if r.kind.is_some() { &r.source } else { "" }, 1, 1);
        let loads = r.measured.as_ref().map_or(0, |m| m.loads as i64);
        if loads_measured && loads == 0 {
            marker(&mut b, &[loaded, ff], "(not loaded)", &r.source);
            continue;
        }
        let mult = if loads_measured { loads } else { 1 };
        if loads_measured {
            b.add(&[loaded, ff], LOADS, mult);
        }
        if r.kind.is_some() {
            file_tokens(&mut b, model, &[loaded, ff], &r.source, r.tokens, mult);
        } else {
            b.add(&[loaded, ff], TOKENS, i64::from(r.tokens) * mult);
        }
    }
    b
}

/// The gzipped profile bytes for `p`.
pub fn bytes(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64) -> anyhow::Result<Vec<u8>> {
    let mut b = build(p, model, skills, cpt);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let comment = if p.sessions.total == 0 {
        format!("aptitude {} profile: static view (tokens x 1); tokens are estimates", env!("CARGO_PKG_VERSION"))
    } else {
        format!(
            "aptitude {} profile: {} sessions ({} user, {} runs, {} other projects); tokens are estimates",
            env!("CARGO_PKG_VERSION"),
            p.sessions.total,
            p.sessions.user,
            p.sessions.runs,
            p.sessions.installed
        )
    };
    let raw = b.encode(&comment, now);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&raw)?;
    Ok(gz.finish()?)
}

/// Write `p` as a gzipped pprof profile to `path`.
pub fn write(p: &Profile, model: &SteeringModel, skills: &[SkillDir], cpt: f64, path: &Path) -> anyhow::Result<()> {
    std::fs::write(path, bytes(p, model, skills, cpt)?)?;
    Ok(())
}
