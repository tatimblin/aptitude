//! `profile --flamegraph` and `aptitude flamegraph`: a pprof profile, or the diff of two, as a
//! self-contained SVG flame graph, made to be read as a picture (a PR body, a README) rather
//! than explored: a title, the totals, values in the boxes, and a footer band naming aptitude,
//! what is measured, the session counts and, for a diff, the colour key.
//!
//! The input is pprof (`profile.proto`), decoded by [`decode`]: the profile `--pprof` writes
//! (encoded in memory) or any file it wrote earlier, so a diff can pair a fresh profile with
//! one from another checkout. Frames merge by their shown name ([`display_name`]), as pprof's
//! flame graph does.
//!
//! **Values.** When the profile's comment gives its session count (aptitude writes
//! `N sessions`), values are per session, so two arms with different run counts compare
//! directly; the static view, or a diff where either side has no count, shows totals.
//!
//! **Diff width and colour.** pprof's diff draws each box as base + new (unchanged text twice
//! as wide, the total near 200%). Gregg's differential flame graph draws the new profile and
//! colours the change, which hides what was removed (a block moved out of SKILL.md would
//! vanish). Here a box's width is the larger of its two sides' own values plus its children's
//! widths: unchanged text is drawn once at its size, removed text at its base size, added text
//! at its new size, so both a removal and the addition it moved to are visible. Colour is the
//! change of the box's total, relative to the larger side: blue = fewer than base, orange =
//! more, gray = unchanged (under 0.5%), deeper for a larger change; a box present on one side
//! only is hatched. Blue/orange (not green/red) so the graph is not read as a code diff, where
//! green means added.

pub mod decode;
pub mod svg;

pub use decode::{decode, Pprof};

/// Default image width, px.
pub const DEFAULT_WIDTH: u32 = 1400;

/// Rendering options.
#[derive(Debug, Clone)]
pub struct Opts {
    /// Sample type to draw (`tokens`, `dispatches`, ...).
    pub sample: String,
    /// Image width, px.
    pub width: u32,
    /// Title; default derived from the profiles' labels ([`title_of`]).
    pub title: Option<String>,
    /// Names of the two sides of a diff; default derived from their labels ([`names_of`]).
    pub names: Option<(String, String)>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { sample: "tokens".into(), width: DEFAULT_WIDTH, title: None, names: None }
    }
}

/// A frame of the merged tree. `base` and `new` are totals (the frame and its children), in
/// shown units (per session when normalized).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Node {
    /// Shown name.
    pub name: String,
    /// Base side total (0 for a single profile).
    pub base: f64,
    /// New side total.
    pub new: f64,
    /// Children, widest first, then by name.
    pub children: Vec<Node>,
}

impl Node {
    fn insert(&mut self, stack: &[String], base: f64, new: f64) {
        self.base += base;
        self.new += new;
        if let Some((first, rest)) = stack.split_first() {
            let i = match self.children.iter().position(|c| &c.name == first) {
                Some(i) => i,
                None => {
                    self.children.push(Node { name: first.clone(), ..Default::default() });
                    self.children.len() - 1
                }
            };
            self.children[i].insert(rest, base, new);
        }
    }

    /// The base side's own value (total minus children), never negative.
    pub fn base_self(&self) -> f64 {
        (self.base - self.children.iter().map(|c| c.base).sum::<f64>()).max(0.0)
    }

    /// The new side's own value.
    pub fn new_self(&self) -> f64 {
        (self.new - self.children.iter().map(|c| c.new).sum::<f64>()).max(0.0)
    }

    /// The width in value units: the new total for a single profile; for a diff, the larger
    /// own value plus the children's spans (see the module docs).
    pub fn span(&self, diff: bool) -> f64 {
        if !diff {
            return self.new;
        }
        self.base_self().max(self.new_self()) + self.children.iter().map(|c| c.span(true)).sum::<f64>()
    }

    /// Change of the total relative to the larger side, in [-1, 1].
    pub fn change(&self) -> f64 {
        let m = self.base.max(self.new);
        if m <= 0.0 {
            0.0
        } else {
            (self.new - self.base) / m
        }
    }

    fn sort(&mut self, diff: bool) {
        for c in &mut self.children {
            c.sort(diff);
        }
        self.children.sort_by(|a, b| {
            b.span(diff).partial_cmp(&a.span(diff)).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.name.cmp(&b.name))
        });
    }
}

/// A frame name as aptitude's pprof writer meant it shown: the model colour key dropped
/// (`m181/opus.requested` → `opus.requested`) and the characters that shield names from
/// pprof's symbol shortening put back (`․` → `.`, `∶∶` → `::`, `∕` → `/`).
pub fn display_name(raw: &str) -> String {
    super::pprof::shown(raw).replace('\u{2024}', ".").replace('\u{2236}', ":").replace('\u{2215}', "/")
}

/// A flame graph ready to draw.
#[derive(Debug, Clone)]
pub struct Graph {
    /// Header title.
    pub title: String,
    /// The tree; its root is the total (`all`).
    pub root: Node,
    /// Whether this is a diff.
    pub diff: bool,
    /// `(base, new)` side names (base unused for a single profile).
    pub names: (String, String),
    /// Sessions per side, when known (`None`: the static view or not stated).
    pub sessions: (Option<u64>, Option<u64>),
    /// Whether values are per session.
    pub per_session: bool,
    /// The sample type drawn.
    pub sample: String,
    /// Image width, px.
    pub width: u32,
}

impl Graph {
    /// What the values are, for the subtitle and footer: `steering tokens per session,
    /// estimated`.
    pub fn measured(&self) -> String {
        let what = match self.sample.as_str() {
            "tokens" => "steering tokens".to_string(),
            "weighted_cost" => "weighted steering cost (input-token equivalents)".to_string(),
            s => s.replace('_', " "),
        };
        let estimated = matches!(self.sample.as_str(), "tokens" | "weighted_cost");
        let mut out = what;
        if self.per_session {
            out.push_str(" per session");
        } else if self.sessions.0.is_none() && self.sessions.1.is_none() {
            out.push_str(", static view (each file once)");
        } else {
            out.push_str(", totals");
        }
        if estimated {
            out.push_str(", estimated");
        }
        out
    }

    /// The unit word for the legend (`tokens`, `dispatches`, ...).
    pub fn unit(&self) -> String {
        match self.sample.as_str() {
            "tokens" | "subagent_tokens" | "weighted_cost" => "tokens".into(),
            s => s.replace('_', " "),
        }
    }
}

/// Build the graph of `new`, or of its diff against `base`.
pub fn graph(base: Option<&Pprof>, new: &Pprof, opts: &Opts) -> anyhow::Result<Graph> {
    let idx = |p: &Pprof, side: &str| {
        p.type_index(&opts.sample).ok_or_else(|| {
            anyhow::anyhow!("{side} profile has no sample type `{}` (it has: {})", opts.sample, p.types.join(", "))
        })
    };
    let ni = idx(new, "the")?;
    let bi = base.map(|b| idx(b, "the base")).transpose()?;
    let sessions = (base.and_then(Pprof::sessions), new.sessions());
    let per_session = match base {
        Some(_) => sessions.0.is_some() && sessions.1.is_some(),
        None => sessions.1.is_some(),
    };
    let scale = |n: Option<u64>| if per_session { 1.0 / n.unwrap_or(1).max(1) as f64 } else { 1.0 };
    let mut root = Node { name: "all".into(), ..Default::default() };
    let shown = |stack: &[String]| stack.iter().map(|s| display_name(s)).collect::<Vec<_>>();
    if let (Some(b), Some(bi)) = (base, bi) {
        let k = scale(sessions.0);
        for s in &b.samples {
            let v = s.values.get(bi).copied().unwrap_or(0);
            if v != 0 {
                root.insert(&shown(&s.stack), v as f64 * k, 0.0);
            }
        }
    }
    let k = scale(sessions.1);
    for s in &new.samples {
        let v = s.values.get(ni).copied().unwrap_or(0);
        if v != 0 {
            root.insert(&shown(&s.stack), 0.0, v as f64 * k);
        }
    }
    let diff = base.is_some();
    root.sort(diff);
    let names = opts.names.clone().unwrap_or_else(|| match base {
        Some(b) => names_of(b, new),
        None => (String::new(), String::new()),
    });
    let title = opts.title.clone().unwrap_or_else(|| title_of(base, new, &root));
    Ok(Graph { title, root, diff, names, sessions, per_session, sample: opts.sample.clone(), width: opts.width.max(400) })
}

/// The label keys tried, in order, to name a diff's sides and to title a graph.
const NAME_KEYS: [&str; 5] = ["variant", "arm", "model", "steering_hash", "origin"];

/// The only value of label `key` in `p`, if it has exactly one.
fn only(p: &Pprof, key: &str) -> Option<String> {
    match p.label_values(key).as_slice() {
        [v] => Some(v.clone()),
        _ => None,
    }
}

/// `(base, new)` names of a diff: the first label whose single value differs between the
/// two (`variant`, then `--label` keys, `arm`, `model`, ...; for `test`, the path parts that
/// differ, `tests/before/x` vs `tests/after/x` → `before` / `after`); else `base` / `new`.
pub fn names_of(base: &Pprof, new: &Pprof) -> (String, String) {
    let mut keys: Vec<String> = vec!["variant".into()];
    keys.extend(new.label_keys().into_iter().filter(|k| !NAME_KEYS.contains(&k.as_str()) && k != "test" && k != "task"));
    keys.extend(NAME_KEYS.iter().skip(1).map(|k| k.to_string()));
    for k in &keys {
        if let (Some(a), Some(b)) = (only(base, k), only(new, k)) {
            if a != b {
                return (a, b);
            }
        }
    }
    if let (Some(a), Some(b)) = (only(base, "test"), only(new, "test")) {
        if a != b {
            let (pa, pb): (Vec<&str>, Vec<&str>) = (a.split('/').collect(), b.split('/').collect());
            if pa.len() == pb.len() {
                let d: Vec<usize> = (0..pa.len()).filter(|i| pa[*i] != pb[*i]).collect();
                if d.len() == 1 {
                    return (pa[d[0]].to_string(), pb[d[0]].to_string());
                }
            }
            return (a, b);
        }
    }
    ("base".into(), "new".into())
}

/// A test path as a title: its file stem (`tests/after/full-loop.aptitude.yaml` →
/// `full-loop`).
fn test_stem(t: &str) -> String {
    let f = t.rsplit('/').next().unwrap_or(t);
    f.trim_end_matches(".aptitude.yaml").trim_end_matches(".aptitude.yml").trim_end_matches(".yaml").to_string()
}

/// The graph's title: the `task` label, else the test (file stem) both sides share, else the
/// skills in the graph (`skill:<name>` frames, widest first: one names it, more are
/// counted), else `steering`.
pub fn title_of(base: Option<&Pprof>, new: &Pprof, root: &Node) -> String {
    let same = |key: &str, f: &dyn Fn(&str) -> String| -> Option<String> {
        let n = only(new, key).map(|v| f(&v))?;
        match base {
            Some(b) => (only(b, key).map(|v| f(&v)) == Some(n.clone())).then_some(n),
            None => Some(n),
        }
    };
    if let Some(t) = same("task", &|v| v.to_string()).or_else(|| same("test", &test_stem)) {
        return t;
    }
    // Skills with a visible share (not the 1-token `(not invoked)` markers).
    let total = root.span(base.is_some());
    let skills: Vec<&str> = root
        .children
        .iter()
        .filter(|c| c.span(base.is_some()) >= total * 0.01)
        .filter_map(|c| c.name.strip_prefix("skill:"))
        .collect();
    match skills.as_slice() {
        [] => "steering".into(),
        [one] => one.to_string(),
        [a, rest @ ..] => format!("{a} + {} more skill{}", rest.len(), if rest.len() == 1 { "" } else { "s" }),
    }
}

/// Render `new` (or its diff against `base`) as SVG.
pub fn render(base: Option<&Pprof>, new: &Pprof, opts: &Opts) -> anyhow::Result<String> {
    Ok(svg::svg(&graph(base, new, opts)?))
}

/// `out` with its extension replaced by `.<suffix>.<ext>` (`fg.svg` → `fg.arm-as_is.svg`).
pub fn sibling(out: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let stem = out.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = out.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "svg".into());
    out.with_file_name(format!("{stem}.{suffix}.{ext}"))
}

#[cfg(test)]
mod tests;
