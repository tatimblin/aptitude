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
//!
//! **Diff focus.** A box with no change below it draws no children (`--full` draws them), and
//! when the deepest frame holding every change spans under [`FOCUS_MAX`] of the root, the
//! graph starts there and the header says so ([`Node::focus_path`]).
//!
//! **Counts and markers.** Count types (unit `count`) are drawn as whole totals, never
//! `0.2` per session; a count diff whose sides ran different session counts scales the base
//! to the new side's. Unused-file markers (`(not opened)`, ...) are pinned to a readable width,
//! and sibling subtrees of markers merge into one box (`(not opened: 74 files)`).
//!
//! **What is measured** comes from the profile: aptitude's writer puts a
//! `measure:<type>=<wording>` comment per sample type; other profiles fall back to
//! `<type> (<unit>)`. `effect` is refused: a pass-rate gap is not additive across frames.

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
    /// Diff only: draw every box, from the root (`--full`); by default a box with no change
    /// below it draws no children and the graph focuses on the change ([`FOCUS_MAX`]).
    pub full: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { sample: "tokens".into(), width: DEFAULT_WIDTH, title: None, names: None, full: false }
    }
}

/// A diff focuses on the deepest frame holding every change when it spans under this share
/// of the root.
pub const FOCUS_MAX: f64 = 0.25;

/// A change under this share of the larger side is drawn as unchanged.
pub const SAME: f64 = 0.005;

/// Whether `name` is an unused-file marker frame (`(not opened)`, `(not loaded)`,
/// `(not invoked)`, or a merged `(not opened: 74 files)`).
pub fn is_marker(name: &str) -> bool {
    name.starts_with("(not ") && name.ends_with(')')
}

/// The kind word of a marker frame: `(not opened)` → `opened`.
fn marker_kind(name: &str) -> &str {
    name.trim_start_matches("(not ").trim_end_matches(')').split(':').next().unwrap_or("")
}

/// The marker kind of `n` when its whole subtree is unused-file markers (a file frame whose
/// only child is `(not opened)`, ...).
fn all_marker(n: &Node) -> Option<String> {
    if is_marker(&n.name) {
        return Some(marker_kind(&n.name).to_string());
    }
    if n.children.is_empty() || n.base_self() > 1e-9 || n.new_self() > 1e-9 {
        return None;
    }
    // Mixed kinds (an uninvoked skill whose references were never opened either) name the
    // widest scope: invoked, then loaded, then opened.
    let kinds: Vec<String> = n.children.iter().map(all_marker).collect::<Option<_>>()?;
    ["invoked", "loaded", "opened"]
        .iter()
        .find(|k| kinds.iter().any(|x| x == *k))
        .map(|k| k.to_string())
        .or_else(|| kinds.first().cloned())
}

/// Merge sibling subtrees that are only markers of one kind into one box,
/// `(not opened: 74 files)`, so a skill with 74 unread references costs one pinned box, not 74.
fn collapse_markers(n: &mut Node) {
    for c in &mut n.children {
        collapse_markers(c);
    }
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, c) in n.children.iter().enumerate() {
        if let Some(k) = all_marker(c) {
            match groups.iter_mut().find(|(g, _)| *g == k) {
                Some(g) => g.1.push(i),
                None => groups.push((k, vec![i])),
            }
        }
    }
    let mut drop: Vec<usize> = Vec::new();
    for (k, idx) in groups.into_iter().filter(|(_, v)| v.len() >= 2) {
        let noun = if k == "invoked" { "skills" } else { "files" };
        let mut m = Node { name: format!("(not {k}: {} {noun})", idx.len()), ..Default::default() };
        for &i in &idx {
            let c = &n.children[i];
            m.base += c.base;
            m.new += c.new;
            m.members.push(c.name.clone());
        }
        drop.extend(idx);
        n.children.push(m);
    }
    drop.sort_unstable();
    for i in drop.into_iter().rev() {
        n.children.remove(i);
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
    /// For a merged marker box (`(not opened: 74 files)`): the names it stands for.
    pub members: Vec<String>,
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

    /// Whether the box's total changed (by [`SAME`] or more).
    pub fn changed(&self) -> bool {
        self.change().abs() >= SAME
    }

    /// Whether the box's own value (total minus children) changed.
    fn self_changed(&self) -> bool {
        let (b, n) = (self.base_self(), self.new_self());
        let m = b.max(n);
        m > 0.0 && ((n - b) / m).abs() >= SAME
    }

    /// Whether any box below this one changed.
    pub fn changed_below(&self) -> bool {
        self.children.iter().any(|c| c.changed() || c.changed_below())
    }

    /// The path (names below this frame) of the deepest frame whose subtree holds every
    /// change: descend while the frame's own value is unchanged and exactly one child holds
    /// a change.
    pub fn focus_path(&self) -> Vec<String> {
        let mut path = Vec::new();
        let mut n = self;
        while !n.self_changed() {
            let mut hit = n.children.iter().filter(|c| c.changed() || c.changed_below());
            match (hit.next(), hit.next()) {
                (Some(c), None) => {
                    path.push(c.name.clone());
                    n = c;
                }
                _ => break,
            }
        }
        path
    }

    /// The frame at `path` below this one (as deep as the path matches).
    pub fn at(&self, path: &[String]) -> &Node {
        path.iter().fold(self, |n, name| n.children.iter().find(|c| &c.name == name).unwrap_or(n))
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
    /// What the sample type measures: the profile's `measure:<type>=` comment, else
    /// `<type> (<unit>)`.
    pub what: String,
    /// The sample type's unit (`tokens`, `count`, ...).
    pub unit: String,
    /// Whether the profile also has `weighted_cost` (the footer points at it under `tokens`).
    pub has_weighted_cost: bool,
    /// Whether the sample type counts events (unit `count`): values are drawn as whole totals.
    pub counts: bool,
    /// For a count diff whose sides have different session counts: the base was scaled to
    /// the new side's sessions.
    pub scaled_base: bool,
    /// Unused-file markers by kind (`opened`, `loaded`, `invoked`): `(kind, base, new)` counts.
    pub markers: Vec<(String, usize, usize)>,
    /// Diff only: whether boxes with no change below draw no children.
    pub collapse: bool,
    /// Diff only: the path of the focused frame (drawn as the top row); empty = the root.
    pub focus: Vec<String>,
}

impl Graph {
    /// The frame drawn as the top row: the focused one, else the root.
    pub fn top(&self) -> &Node {
        self.root.at(&self.focus)
    }

    /// A value as shown: whole numbers for counts.
    pub fn v(&self, v: f64) -> f64 {
        if self.counts {
            v.round()
        } else {
            v
        }
    }

    /// What the values are, for the subtitle and footer: `estimated steering tokens per
    /// session`, `tool calls traced to a steering line, total over 5 sessions`.
    pub fn measured(&self) -> String {
        let mut out = self.what.clone();
        let n = |s: Option<u64>| s.map_or(String::new(), |n| format!(" over {n} session{}", if n == 1 { "" } else { "s" }));
        if self.counts && (self.sessions.0.is_some() || self.sessions.1.is_some()) {
            if self.scaled_base {
                let k = self.sessions.1.unwrap_or(1);
                out.push_str(&format!(", totals ({} scaled to {k} session{})", self.names.0, if k == 1 { "" } else { "s" }));
            } else if self.diff {
                out.push_str(", totals");
            } else {
                out.push_str(&format!(", total{}", n(self.sessions.1)));
            }
        } else if self.per_session {
            out.push_str(" per session");
        } else if self.sessions.0.is_none() && self.sessions.1.is_none() {
            out.push_str(", static view (each file once)");
        } else {
            out.push_str(", totals");
        }
        out
    }

    /// The unit word for the legend: the unit (`tokens`), or for counts the type
    /// (`dispatches`).
    pub fn unit(&self) -> String {
        if self.counts || self.unit.is_empty() {
            self.sample.replace('_', " ")
        } else {
            self.unit.clone()
        }
    }
}

/// What `sample` measures, from a `measure:<sample>=<wording>` comment of `profiles`, else
/// `<sample> (<unit>)`.
fn what_of(profiles: &[&Pprof], sample: &str, unit: &str) -> String {
    let key = format!("measure:{sample}=");
    profiles
        .iter()
        .flat_map(|p| p.comments.iter())
        .find_map(|c| c.strip_prefix(&key).map(str::trim).filter(|w| !w.is_empty()).map(str::to_string))
        .unwrap_or_else(|| {
            let s = sample.replace('_', " ");
            if unit.is_empty() || unit == sample {
                s
            } else {
                format!("{s} ({unit})")
            }
        })
}

/// Build the graph of `new`, or of its diff against `base`.
pub fn graph(base: Option<&Pprof>, new: &Pprof, opts: &Opts) -> anyhow::Result<Graph> {
    anyhow::ensure!(
        opts.sample != "effect",
        "`effect` is not additive across frames (a pass-rate gap summed over items means nothing); see `run --stats`"
    );
    let idx = |p: &Pprof, side: &str| {
        p.type_index(&opts.sample).ok_or_else(|| {
            anyhow::anyhow!("{side} profile has no sample type `{}` (it has: {})", opts.sample, p.types.join(", "))
        })
    };
    let ni = idx(new, "the")?;
    let bi = base.map(|b| idx(b, "the base")).transpose()?;
    let sessions = (base.and_then(Pprof::sessions), new.sessions());
    let unit = new.units.get(ni).cloned().unwrap_or_default();
    // Counts are drawn as whole totals (a per-session 0.2 call reads as nonsense); a count
    // diff whose sides ran different session counts scales the base to the new side's.
    let counts = unit == "count";
    let both = match base {
        Some(_) => sessions.0.is_some() && sessions.1.is_some(),
        None => sessions.1.is_some(),
    };
    let per_session = both && !counts;
    let scaled_base = counts && both && base.is_some() && sessions.0 != sessions.1;
    let scale = |n: Option<u64>, is_base: bool| {
        if per_session {
            1.0 / n.unwrap_or(1).max(1) as f64
        } else if scaled_base && is_base {
            sessions.1.unwrap_or(1) as f64 / sessions.0.unwrap_or(1).max(1) as f64
        } else {
            1.0
        }
    };
    let mut root = Node { name: "all".into(), ..Default::default() };
    let shown = |stack: &[String]| stack.iter().map(|s| display_name(s)).collect::<Vec<_>>();
    if let (Some(b), Some(bi)) = (base, bi) {
        let k = scale(sessions.0, true);
        for s in &b.samples {
            let v = s.values.get(bi).copied().unwrap_or(0);
            if v != 0 {
                root.insert(&shown(&s.stack), v as f64 * k, 0.0);
            }
        }
    }
    let k = scale(sessions.1, false);
    for s in &new.samples {
        let v = s.values.get(ni).copied().unwrap_or(0);
        if v != 0 {
            root.insert(&shown(&s.stack), 0.0, v as f64 * k);
        }
    }
    let diff = base.is_some();
    root.sort(diff);
    let title = opts.title.clone().unwrap_or_else(|| title_of(base, new, &root));
    collapse_markers(&mut root);
    root.sort(diff);
    let markers = markers_of(base, new);
    let names = opts.names.clone().unwrap_or_else(|| match base {
        Some(b) => names_of(b, new),
        None => (String::new(), String::new()),
    });
    let focus = if diff && !opts.full { focus_of(&root) } else { Vec::new() };
    let profiles: Vec<&Pprof> = std::iter::once(new).chain(base).collect();
    Ok(Graph {
        title,
        diff,
        names,
        sessions,
        per_session,
        sample: opts.sample.clone(),
        width: opts.width.max(400),
        what: what_of(&profiles, &opts.sample, &unit),
        unit,
        has_weighted_cost: new.type_index("weighted_cost").is_some(),
        counts,
        scaled_base,
        markers,
        collapse: diff && !opts.full,
        focus,
        root,
    })
}

/// The focus of a diff: the path of [`Node::focus_path`] when that frame spans under
/// [`FOCUS_MAX`] of the root, else empty (draw from the root).
pub fn focus_of(root: &Node) -> Vec<String> {
    let path = root.focus_path();
    let share = root.at(&path).span(true) / root.span(true).max(f64::MIN_POSITIVE);
    if !path.is_empty() && share < FOCUS_MAX {
        path
    } else {
        Vec::new()
    }
}

/// Unused-file markers by kind, `(kind, base, new)`: one marker sample per unused file or
/// skill.
fn markers_of(base: Option<&Pprof>, new: &Pprof) -> Vec<(String, usize, usize)> {
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    for (side, p) in [(0, base), (1, Some(new))] {
        let Some(p) = p else { continue };
        for s in &p.samples {
            let Some(leaf) = s.stack.last().map(|f| display_name(f)).filter(|f| is_marker(f)) else { continue };
            let k = marker_kind(&leaf).to_string();
            let i = out.iter().position(|(w, _, _)| *w == k).unwrap_or_else(|| {
                out.push((k, 0, 0));
                out.len() - 1
            });
            if side == 0 {
                out[i].1 += 1;
            } else {
                out[i].2 += 1;
            }
        }
    }
    out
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
    keys.extend(
        new.label_keys().into_iter().filter(|k| !NAME_KEYS.contains(&k.as_str()) && !["test", "task", "repo"].contains(&k.as_str())),
    );
    keys.extend(NAME_KEYS.iter().skip(1).map(|k| k.to_string()));
    keys.push("repo".into());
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

/// The graph's title: the `task` label, else the test (file stem) both sides share, else
/// `<repo>: steering` from the `repo` label, else the skills in the graph (`skill:<name>`
/// frames, widest first: one names it, more are counted) when they are at least half of it,
/// else `steering`.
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
    if let Some(r) = same("repo", &|v| v.to_string()) {
        return format!("{r}: steering");
    }
    let total = root.span(base.is_some());
    // A codebase profile is mostly CLAUDE.md / AGENTS.md: naming its skills would mislead.
    let skill_share: f64 = root.children.iter().filter(|c| c.name.starts_with("skill:")).map(|c| c.span(base.is_some())).sum();
    if skill_share < total * 0.5 {
        return "steering".into();
    }
    // Skills with a visible share (not the 1-token `(not invoked)` markers).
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
