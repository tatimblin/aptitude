//! Writing the profile as a pprof `Profile` (gzipped protobuf, `profile.proto`), hand-encoded.
//!
//! Sample types (all values on every sample, unused ones zero): `loads` (count), `tokens`
//! (estimated tokens), `opens` (count), `invocations` (count), `mentions` (count, sections
//! only). The default is `tokens`.
//!
//! Stacks, root first: `kind › source › section@line`. Kinds:
//! - `loaded › <source> › <source>#<section>@<item line>`: `loads` on the source frame,
//!   `tokens` per item (item tokens × loads) when the source is in the steering model,
//!   else the measured tokens on the source frame;
//! - `skill › <name> › <SKILL.md>#<section>@<item line>`: `invocations` on the skill frame,
//!   `tokens` per SKILL.md item × invocations (or the measured injected tokens);
//! - `skill_file › <name> › <file>@1`: `opens`;
//! - `section › <SKILL.md> › <SKILL.md>#<section>@<line>`: `mentions` = invocations whose
//!   tool calls mention one of the section's names (name matching).
//!
//! Functions are named `path` or `path#section` with `filename` = the repo-relative path and
//! `start_line` = the first line, so `go tool pprof -top` and `-list <file>` (run from the
//! repo root) work.

use std::collections::HashMap;
use std::io::Write;

use super::measure::Profile;
use crate::steering::{ItemKind, SteeringModel};

const LOADS: usize = 0;
const TOKENS: usize = 1;
const OPENS: usize = 2;
const INVOCATIONS: usize = 3;
const MENTIONS: usize = 4;
const N: usize = 5;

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

    /// The location for function (`name`, `filename`, `start_line`) at `line`.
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

    /// Add a sample; `stack` is root first. Samples with all-zero values are dropped.
    pub fn sample(&mut self, stack: &[u64], values: [i64; N]) {
        if values.iter().all(|v| *v == 0) {
            return;
        }
        let mut leaf_first = stack.to_vec();
        leaf_first.reverse();
        self.samples.push((leaf_first, values));
    }

    /// The encoded (uncompressed) `Profile` message.
    pub fn encode(&mut self, comment: &str, time_nanos: i64) -> Vec<u8> {
        let types = [
            ("loads", "count"),
            ("tokens", "tokens"),
            ("opens", "count"),
            ("invocations", "count"),
            ("mentions", "count"),
        ];
        let st: Vec<(i64, i64)> = types.iter().map(|(t, u)| (self.s(t), self.s(u))).collect();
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

fn vals(idx: usize, v: i64) -> [i64; N] {
    let mut a = [0; N];
    a[idx] = v;
    a
}

/// Per-item `(function name, start line, item line, tokens)` of a model source, skipping
/// frontmatter.
fn items(model: &SteeringModel, path: &str) -> Vec<(String, i64, i64, i64)> {
    let mut first: HashMap<String, i64> = HashMap::new();
    model
        .items
        .iter()
        .filter(|i| i.source.to_string_lossy() == path && i.kind != ItemKind::Frontmatter)
        .map(|i| {
            let name = if i.section.is_empty() { path.to_string() } else { format!("{path}#{}", i.section.join("/")) };
            let start = *first.entry(name.clone()).or_insert(i64::from(i.lines.0));
            (name, start, i64::from(i.lines.0), i64::from(i.tokens))
        })
        .collect()
}

/// Build the pprof profile for `p`.
pub fn build(p: &Profile, model: &SteeringModel) -> Builder {
    let mut b = Builder::new();
    let loaded = b.frame("loaded", "", 0, 0);
    for r in &p.loaded {
        if r.loads == 0 {
            continue;
        }
        let src = b.frame(&r.source, &r.source, 1, 1);
        b.sample(&[loaded, src], vals(LOADS, r.loads as i64));
        let its = items(model, &r.source);
        if its.is_empty() {
            b.sample(&[loaded, src], vals(TOKENS, i64::from(r.tokens) * r.loads as i64));
        }
        for (name, start, line, tok) in its {
            let f = b.frame(&name, &r.source, start, line);
            b.sample(&[loaded, src, f], vals(TOKENS, tok * r.loads as i64));
        }
    }
    let skill = b.frame("skill", "", 0, 0);
    for r in p.skills.iter().filter(|r| r.invocations > 0) {
        let sf = b.frame(&format!("skill:{}", r.skill), "", 0, 0);
        b.sample(&[skill, sf], vals(INVOCATIONS, r.invocations as i64));
        let md = p.skill_files.iter().find(|f| f.skill == r.skill).map(|f| format!("{}/SKILL.md", f.dir));
        let its = md.as_deref().map(|m| items(model, m)).unwrap_or_default();
        if its.is_empty() {
            let t = i64::from(r.injected_tokens.unwrap_or(0)) * r.invocations as i64;
            b.sample(&[skill, sf], vals(TOKENS, t));
        }
        for (name, start, line, tok) in its {
            let f = b.frame(&name, md.as_deref().unwrap_or(""), start, line);
            b.sample(&[skill, sf, f], vals(TOKENS, tok * r.invocations as i64));
        }
    }
    let kf = b.frame("skill_file", "", 0, 0);
    for sfiles in &p.skill_files {
        let sf = b.frame(&format!("skill:{}", sfiles.skill), "", 0, 0);
        for f in &sfiles.files {
            let ff = b.frame(&f.path, &f.path, 1, 1);
            b.sample(&[kf, sf, ff], vals(OPENS, f.opened as i64));
        }
    }
    if let Some(secs) = &p.sections {
        let ks = b.frame("section", "", 0, 0);
        for s in secs {
            let src = b.frame(&s.source, &s.source, 1, 1);
            let name = if s.section == "(top)" { s.source.clone() } else { format!("{}#{}", s.source, s.section.replace(" › ", "/")) };
            let f = b.frame(&name, &s.source, i64::from(s.line), i64::from(s.line));
            b.sample(&[ks, src, f], vals(MENTIONS, s.hot as i64));
        }
    }
    b
}

/// Write `p` as a gzipped pprof profile to `path`.
pub fn write(p: &Profile, model: &SteeringModel, path: &std::path::Path) -> anyhow::Result<()> {
    let mut b = build(p, model);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let comment = format!(
        "aptitude {} profile: {} sessions ({} user, {} runs); tokens are estimates",
        env!("CARGO_PKG_VERSION"),
        p.sessions.total,
        p.sessions.user,
        p.sessions.runs
    );
    let raw = b.encode(&comment, now);
    let f = std::fs::File::create(path)?;
    let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
    gz.write_all(&raw)?;
    gz.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_encoding() {
        let mut v = Vec::new();
        varint(&mut v, 300);
        assert_eq!(v, vec![0xac, 0x02]);
    }

    #[test]
    fn builder_dedupes_frames_and_drops_zero_samples() {
        let mut b = Builder::new();
        let a = b.frame("f", "x.md", 1, 3);
        assert_eq!(a, b.frame("f", "x.md", 1, 3));
        assert_ne!(a, b.frame("f", "x.md", 1, 4));
        b.sample(&[a], [0; N]);
        b.sample(&[a], [1, 0, 0, 0, 0]);
        assert_eq!(b.samples.len(), 1);
        let bytes = b.encode("c", 0);
        assert!(!bytes.is_empty());
        assert_eq!(b.strings[0], "");
    }
}
