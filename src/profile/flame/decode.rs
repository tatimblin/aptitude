//! Read a pprof `Profile` (`profile.proto`, gzipped or not) into the parts a flame graph
//! needs: sample types, root-first stacks of function names, values, string labels and the
//! comments. Any pprof file reads, not only aptitude's; names are shown as aptitude's
//! writer meant them ([`super::display_name`]).

use std::io::Read;

/// One decoded sample.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// Function names, root first (inlined frames expanded, caller first).
    pub stack: Vec<String>,
    /// One value per sample type.
    pub values: Vec<i64>,
    /// String labels `(key, value)`.
    pub labels: Vec<(String, String)>,
}

/// A decoded profile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pprof {
    /// Sample type names (`tokens`, `invocations`, ...), by value index.
    pub types: Vec<String>,
    /// Sample type units, by value index.
    pub units: Vec<String>,
    /// The samples.
    pub samples: Vec<Sample>,
    /// The profile's comments (aptitude writes one: the session counts).
    pub comments: Vec<String>,
    /// The default sample type, when set.
    pub default_type: Option<String>,
}

impl Pprof {
    /// The index of sample type `name`.
    pub fn type_index(&self, name: &str) -> Option<usize> {
        self.types.iter().position(|t| t == name)
    }

    /// The sessions the profile was measured on, from aptitude's comment (`N sessions`, `1 session`);
    /// `None` for the static view or a comment that does not say.
    pub fn sessions(&self) -> Option<u64> {
        self.comments.iter().find_map(|c| {
            let words: Vec<&str> = c.split_whitespace().collect();
            words.windows(2).find_map(|w| {
                matches!(w[1].trim_end_matches([';', ',', ')']), "sessions" | "session").then(|| w[0].parse().ok()).flatten().filter(|n| *n > 0)
            })
        })
    }

    /// The distinct values of label `key` over all samples, sorted.
    pub fn label_values(&self, key: &str) -> Vec<String> {
        let mut v: Vec<String> =
            self.samples.iter().flat_map(|s| s.labels.iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone())).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Every label key, sorted.
    pub fn label_keys(&self) -> Vec<String> {
        let mut v: Vec<String> = self.samples.iter().flat_map(|s| s.labels.iter().map(|(k, _)| k.clone())).collect();
        v.sort();
        v.dedup();
        v
    }
}

/// Decode `bytes`, gunzipping first when they start with the gzip magic.
pub fn decode(bytes: &[u8]) -> anyhow::Result<Pprof> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(bytes).read_to_end(&mut raw)?;
        decode_raw(&raw)
    } else {
        decode_raw(bytes)
    }
}

/// A field value: a varint, or the bytes of a length-delimited field.
enum Val<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

fn varint(b: &[u8], i: &mut usize) -> anyhow::Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let byte = *b.get(*i).ok_or_else(|| anyhow::anyhow!("pprof: truncated varint"))?;
        *i += 1;
        anyhow::ensure!(shift < 64, "pprof: varint too long");
        v |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(v);
        }
        shift += 7;
    }
}

/// `(field number, value)` of each field of a message, in order.
fn fields(b: &[u8]) -> anyhow::Result<Vec<(u64, Val<'_>)>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let key = varint(b, &mut i)?;
        let v = match key & 7 {
            0 => Val::Int(varint(b, &mut i)?),
            1 => {
                anyhow::ensure!(i + 8 <= b.len(), "pprof: truncated fixed64");
                i += 8;
                continue;
            }
            2 => {
                let n = varint(b, &mut i)? as usize;
                anyhow::ensure!(i + n <= b.len(), "pprof: truncated field");
                let s = &b[i..i + n];
                i += n;
                Val::Bytes(s)
            }
            5 => {
                anyhow::ensure!(i + 4 <= b.len(), "pprof: truncated fixed32");
                i += 4;
                continue;
            }
            w => anyhow::bail!("pprof: unsupported wire type {w}"),
        };
        out.push((key >> 3, v));
    }
    Ok(out)
}

/// The values of a repeated varint field, packed or not.
fn ints(fs: &[(u64, Val)], f: u64) -> anyhow::Result<Vec<u64>> {
    let mut out = Vec::new();
    for (k, v) in fs {
        if *k != f {
            continue;
        }
        match v {
            Val::Int(n) => out.push(*n),
            Val::Bytes(b) => {
                let mut i = 0;
                while i < b.len() {
                    out.push(varint(b, &mut i)?);
                }
            }
        }
    }
    Ok(out)
}

fn int(fs: &[(u64, Val)], f: u64) -> u64 {
    fs.iter().rev().find_map(|(k, v)| match v {
        Val::Int(n) if *k == f => Some(*n),
        _ => None,
    })
    .unwrap_or(0)
}

fn msgs<'a>(fs: &[(u64, Val<'a>)], f: u64) -> Vec<&'a [u8]> {
    fs.iter()
        .filter_map(|(k, v)| match v {
            Val::Bytes(b) if *k == f => Some(*b),
            _ => None,
        })
        .collect()
}

fn decode_raw(raw: &[u8]) -> anyhow::Result<Pprof> {
    let top = fields(raw)?;
    let strings: Vec<String> = msgs(&top, 6).iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    let s = |i: u64| strings.get(i as usize).cloned().unwrap_or_default();
    let mut types = Vec::new();
    let mut units = Vec::new();
    for m in msgs(&top, 1) {
        let fs = fields(m)?;
        types.push(s(int(&fs, 1)));
        units.push(s(int(&fs, 2)));
    }
    let mut funcs = std::collections::HashMap::new();
    for m in msgs(&top, 5) {
        let fs = fields(m)?;
        funcs.insert(int(&fs, 1), s(int(&fs, 2)));
    }
    // A location's frames, caller first (pprof lists inlined callees first).
    let mut locs: std::collections::HashMap<u64, Vec<String>> = std::collections::HashMap::new();
    for m in msgs(&top, 4) {
        let fs = fields(m)?;
        let mut names = Vec::new();
        for ln in msgs(&fs, 4) {
            let lf = fields(ln)?;
            names.push(funcs.get(&int(&lf, 1)).cloned().unwrap_or_else(|| "?".into()));
        }
        if names.is_empty() {
            names.push(format!("0x{:x}", int(&fs, 3)));
        }
        names.reverse();
        locs.insert(int(&fs, 1), names);
    }
    let mut samples = Vec::new();
    for m in msgs(&top, 2) {
        let fs = fields(m)?;
        let mut stack = Vec::new();
        for id in ints(&fs, 1)?.iter().rev() {
            stack.extend(locs.get(id).cloned().unwrap_or_else(|| vec!["?".into()]));
        }
        let values = ints(&fs, 2)?.into_iter().map(|v| v as i64).collect();
        let mut labels = Vec::new();
        for l in msgs(&fs, 3) {
            let lf = fields(l)?;
            let v = int(&lf, 2);
            if v != 0 {
                labels.push((s(int(&lf, 1)), s(v)));
            }
        }
        samples.push(Sample { stack, values, labels });
    }
    let comments = ints(&top, 13)?.into_iter().map(s).collect();
    let dt = int(&top, 14);
    Ok(Pprof { types, units, samples, comments, default_type: (dt != 0).then(|| s(dt)) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::pprof::{Builder, TOKENS};

    #[test]
    fn decodes_what_the_writer_wrote() {
        let mut b = Builder::new();
        b.set_extra(&[("variant".into(), "pr".into())]);
        let root = b.frame("skill:x", "", 0, 0);
        let file = b.frame("skills/x/SKILL.md", "skills/x/SKILL.md", 1, 1);
        b.add(&[root, file], TOKENS, 120);
        let raw = b.encode("aptitude 0.0.0 profile: 5 sessions (5 user, 0 runs, 0 other projects)", 0);
        let p = decode(&raw).unwrap();
        assert_eq!(p.types[TOKENS], "tokens");
        assert_eq!(p.default_type.as_deref(), Some("tokens"));
        assert_eq!(p.samples.len(), 1);
        assert_eq!(p.samples[0].stack, ["skill:x", "skills/x/SKILL\u{2024}md"]);
        assert_eq!(p.samples[0].values[TOKENS], 120);
        assert_eq!(p.label_values("variant"), ["pr"]);
        assert_eq!(p.sessions(), Some(5));
        // Gzipped reads the same.
        let gz = crate::profile::pprof::finish(&mut b, "static view").unwrap();
        let q = decode(&gz).unwrap();
        assert_eq!(q.samples, p.samples);
        assert_eq!(q.sessions(), None);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(&[0x0a, 0xff]).is_err());
    }
}
