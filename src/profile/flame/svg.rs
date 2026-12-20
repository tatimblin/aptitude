//! Draw a [`Graph`] as a self-contained SVG: no scripts, no web fonts, no external
//! references, so it shows the same opened directly, in an `<img>`, or in a GitHub PR body
//! through `raw.githubusercontent.com` (served as `image/svg+xml`, proxied by camo). Tooltips
//! (`<title>`) show only when the file is opened directly; the boxes carry their values as
//! text so the picture reads without them.
//!
//! Layout, top to bottom: a header (title; the totals), the graph (root `all` on top, as
//! pprof's flame graph draws it), and a footer band (aptitude's version, what is measured,
//! the session counts, the colour key). Labels are monospace, so their width is predictable
//! and truncation (`…`) never overflows a box.

use super::{is_marker, Graph, Node, SAME};

const PAD: f64 = 16.0;
const HEADER: f64 = 64.0;
const ROW: f64 = 20.0;
const BOX: f64 = 18.0;
const FOOTER: f64 = 58.0;
/// Box label size, px, and the advance of one monospace character at that size (0.6 em
/// for Menlo, SF Mono, Consolas, DejaVu/Liberation Mono, plus a margin).
const LABEL_PX: f64 = 12.0;
const CHAR_W: f64 = 7.4;
/// Boxes narrower than this are not drawn.
const MIN_W: f64 = 0.6;
/// Width, px, an unused-file marker box is pinned to (a merged one widens to fit `∅74`);
/// all markers together take at most [`MARKER_CAP`] of the width.
const MARKER_PX: f64 = 10.0;
const MARKER_CAP: f64 = 0.1;

const SANS: &str = "-apple-system,BlinkMacSystemFont,'Segoe UI','Helvetica Neue',Helvetica,Arial,sans-serif";
const MONO: &str = "ui-monospace,SFMono-Regular,Menlo,Consolas,'Liberation Mono','DejaVu Sans Mono',monospace";

/// Unchanged / neutral fill.
const GRAY: (u8, u8, u8) = (224, 223, 218);
/// Fewer than base: light → deep.
const BLUE: [(u8, u8, u8); 2] = [(214, 228, 245), (84, 141, 212)];
/// More than base: light → deep.
const ORANGE: [(u8, u8, u8); 2] = [(252, 228, 202), (236, 140, 62)];

/// Escape text for XML.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\t' => o.push(' '),
            c => o.push(c),
        }
    }
    o
}

/// `s` cut to at most `max` characters, ending in `…` when cut.
pub fn fit(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// A value for a box or the header: `845`, `12.3k`, `1.2M`; one decimal under 10.
pub fn compact(v: f64) -> String {
    let a = v.abs();
    let s = if a >= 999_950.0 {
        format!("{:.1}M", a / 1e6)
    } else if a >= 9_999.5 {
        format!("{:.1}k", a / 1e3)
    } else if a >= 999.5 {
        format!("{}k", format!("{:.2}", a / 1e3).trim_end_matches('0').trim_end_matches('.'))
    } else if a >= 9.95 || a == a.round() {
        format!("{:.0}", a)
    } else {
        format!("{:.1}", a)
    };
    let s = s.replace(".0k", "k").replace(".0M", "M");
    if v < 0.0 && s != "0" {
        format!("\u{2212}{s}")
    } else {
        s
    }
}

/// A value with digit grouping, for tooltips and the header: `18,894`, `3.4` under 10.
pub fn full(v: f64) -> String {
    let a = v.abs();
    let s = if a < 9.95 && a != a.round() { format!("{a:.1}") } else { crate::fmt::thousands(a.round() as u64) };
    if v < 0.0 && s != "0" {
        format!("\u{2212}{s}")
    } else {
        s
    }
}

/// A signed change as a percentage of `base`: `−13%`, `+2%`, `new` when base is 0.
pub fn pct(base: f64, new: f64) -> String {
    if base <= 0.0 {
        return if new > 0.0 { "new".into() } else { "0%".into() };
    }
    let p = (new - base) / base * 100.0;
    let r = if p.abs() < 9.95 && p.abs() >= 0.05 { format!("{:.1}", p.abs()) } else { format!("{:.0}", p.abs()) };
    match () {
        _ if r == "0" || r == "0.0" => "0%".into(),
        _ if p < 0.0 => format!("\u{2212}{r}%"),
        _ => format!("+{r}%"),
    }
}

fn rgb((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// The fill of a diff box: gray when unchanged, else blue (fewer) or orange (more), deeper
/// the larger the relative change.
pub fn diff_fill(n: &Node) -> String {
    let r = n.change();
    if r.abs() < SAME {
        return rgb(GRAY);
    }
    let t = 0.2 + 0.8 * r.abs();
    let [lo, hi] = if r < 0.0 { BLUE } else { ORANGE };
    rgb(mix(lo, hi, t))
}

/// What a frame is, for the single-profile colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Root,
    Group,
    File,
    Heading,
    Reference,
    Item,
    Marker,
    Unused,
    Model(&'static str),
}

impl Kind {
    /// The kind of `name` at `depth` (0 = root).
    pub fn of(name: &str, depth: usize) -> Kind {
        if depth == 0 {
            return Kind::Root;
        }
        for fam in ["opus", "sonnet", "haiku", "inherit", "other"] {
            if name.starts_with(&format!("{fam}.requested")) || name.starts_with(&format!("{fam}.ran on")) {
                return Kind::Model(fam);
            }
        }
        if depth == 1 {
            return Kind::Group;
        }
        if name.starts_with('#') {
            Kind::Heading
        } else if name.starts_with('\u{2192}') {
            Kind::Reference
        } else if name.starts_with('(') && name.ends_with(')') {
            Kind::Marker
        } else if !name.contains(' ') && (name.contains('/') || name.contains('.')) {
            Kind::File
        } else {
            Kind::Item
        }
    }

    fn fill(self) -> (u8, u8, u8) {
        match self {
            Kind::Root => (222, 219, 210),
            Kind::Group => (218, 203, 178),
            Kind::File => (240, 178, 122),
            Kind::Heading => (247, 207, 150),
            Kind::Reference => (206, 192, 234),
            Kind::Item => (252, 230, 196),
            Kind::Marker => GRAY,
            Kind::Unused => (250, 249, 245),
            Kind::Model("opus") => (196, 176, 240),
            Kind::Model("sonnet") => (170, 204, 242),
            Kind::Model("haiku") => (178, 222, 178),
            Kind::Model("inherit") => (244, 228, 140),
            Kind::Model(_) => (244, 196, 150),
        }
    }
}

/// One drawn box.
struct Bx<'a> {
    node: &'a Node,
    x: f64,
    w: f64,
    depth: usize,
}

/// `(pinned px, value)` of the unused-file markers under `n`: a marker box is pinned to
/// [`MARKER_PX`] whatever its value (a merged one, `(not opened: 74 files)`, to fit `∅74`),
/// so its ancestors widen by that much.
fn marked_px(n: &Node, diff: bool) -> (f64, f64) {
    if is_marker(&n.name) {
        let px = if n.members.is_empty() {
            MARKER_PX
        } else {
            MARKER_PX.max(8.0 + CHAR_W * (1 + n.members.len().to_string().len()) as f64)
        };
        return (px, n.span(diff));
    }
    n.children.iter().map(|c| marked_px(c, diff)).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1))
}

/// The boxes of the graph, pre-order, with their x and width in px. A diff draws from the
/// focused frame ([`Graph::top`]), and with [`Graph::collapse`] a box with no change below
/// draws no children.
fn layout(g: &Graph) -> Vec<Bx<'_>> {
    let inner = f64::from(g.width) - 2.0 * PAD;
    let top = g.top();
    let total = top.span(g.diff);
    // Pinned markers take their px first (at most a tenth of the width); the rest is shared
    // by value.
    let (m, mv) = marked_px(top, g.diff);
    let pinned = m.min(inner * MARKER_CAP);
    let shrink = if m > 0.0 { pinned / m } else { 0.0 };
    let rest = total - mv;
    let scale = if rest > 0.0 { (inner - pinned) / rest } else { 0.0 };
    let px = |n: &Node| {
        let (k, kv) = marked_px(n, g.diff);
        (n.span(g.diff) - kv) * scale + k * shrink
    };
    let mut out = Vec::new();
    fn walk<'a>(n: &'a Node, x: f64, depth: usize, g: &Graph, scale: f64, px: &dyn Fn(&Node) -> f64, out: &mut Vec<Bx<'a>>) {
        let w = px(n);
        if w < MIN_W && depth > 0 {
            return;
        }
        out.push(Bx { node: n, x, w, depth });
        if g.collapse && !n.changed_below() {
            return;
        }
        let mut cx = x;
        if g.diff {
            // A diff box's own value is drawn first: the larger side's, left of its children.
            cx += n.base_self().max(n.new_self()) * scale;
        }
        for c in &n.children {
            walk(c, cx, depth + 1, g, scale, px, out);
            cx += px(c);
        }
    }
    walk(top, PAD, 0, g, scale, &px, &mut out);
    out
}

/// The value text of a box: `12.3k`; in a diff `1.9k → 1.2k (−37%)` when changed, `0 → 35`
/// when on one side only, the size when unchanged. Counts are whole numbers.
fn value_text(g: &Graph, n: &Node) -> String {
    let (b, v) = (g.v(n.base), g.v(n.new));
    if !g.diff || !n.changed() {
        compact(v)
    } else if n.base <= 0.0 || n.new <= 0.0 {
        format!("{} \u{2192} {}", compact(b), compact(v))
    } else {
        format!("{} \u{2192} {} ({})", compact(b), compact(v), pct(n.base, n.new))
    }
}

/// The label of a box `chars` characters wide: name and value; else the name cut with `…`
/// and the value, when at least 8 characters of the name still fit; else the name, cut.
pub fn label(name: &str, value: &str, chars: usize) -> String {
    let both = format!("{name}\u{a0}\u{a0}{value}");
    if both.chars().count() <= chars {
        return both;
    }
    if chars < 4 {
        return String::new();
    }
    let room = chars.saturating_sub(value.chars().count() + 2);
    if room >= 8 {
        return format!("{}\u{a0}\u{a0}{value}", fit(name, room));
    }
    fit(name, chars)
}

fn tooltip(g: &Graph, n: &Node, path: &str) -> String {
    if !n.members.is_empty() {
        let mut t = path.to_string();
        for m in n.members.iter().take(30) {
            t.push_str(&format!("\n  {m}"));
        }
        if n.members.len() > 30 {
            t.push_str(&format!("\n  \u{2026} {} more", n.members.len() - 30));
        }
        return t;
    }
    let unit = g.unit();
    if g.diff {
        let only = if n.new <= 0.0 {
            format!(" (only in {})", g.names.0)
        } else if n.base <= 0.0 {
            format!(" (only in {})", g.names.1)
        } else {
            String::new()
        };
        format!(
            "{path}\n{}: {} {unit}\n{}: {} {unit}\nchange: {} ({}){only}",
            g.names.0,
            full(g.v(n.base)),
            g.names.1,
            full(g.v(n.new)),
            full(g.v(n.new) - g.v(n.base)),
            pct(n.base, n.new)
        )
    } else {
        format!("{path}\n{} {unit}", full(g.v(n.new)))
    }
}

/// The SVG of `g`.
pub fn svg(g: &Graph) -> String {
    let boxes = layout(g);
    let depth = boxes.iter().map(|b| b.depth).max().unwrap_or(0);
    let w = f64::from(g.width);
    let graph_top = header_h(g);
    let graph_h = (depth + 1) as f64 * ROW;
    let footer_top = graph_top + graph_h + 12.0;
    let h = footer_top + footer_h(g);
    let mut o = String::new();
    o.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w:.0}\" height=\"{h:.0}\" viewBox=\"0 0 {w:.0} {h:.0}\" role=\"img\" aria-label=\"{}\">\n",
        esc(&format!("{}: {}", g.title, g.measured()))
    ));
    o.push_str(&format!(
        "<title>{}</title>\n<style>text{{font-family:{SANS};fill:#1f1f1c}}.l{{font-family:{MONO};font-size:{LABEL_PX}px}}.t{{font-size:19px;font-weight:600}}.s{{font-size:13px;fill:#55534c}}.f{{font-size:12px;fill:#55534c}}.b{{font-size:13px;font-weight:600}}</style>\n",
        esc(&g.title)
    ));
    o.push_str(
        "<defs><pattern id=\"only\" width=\"6\" height=\"6\" patternUnits=\"userSpaceOnUse\" patternTransform=\"rotate(45)\"><rect width=\"2\" height=\"6\" fill=\"#ffffff\" fill-opacity=\"0.55\"/></pattern></defs>\n",
    );
    o.push_str(&format!("<rect width=\"{w:.0}\" height=\"{h:.0}\" fill=\"#fcfbf8\"/>\n"));
    // Header.
    o.push_str(&format!("<text class=\"t\" x=\"{PAD}\" y=\"30\">{}</text>\n", esc(&g.title)));
    o.push_str(&format!("<text class=\"s\" x=\"{PAD}\" y=\"51\">{}</text>\n", esc(&subtitle(g))));
    if let Some(f) = focus_text(g) {
        o.push_str(&format!("<text class=\"s\" x=\"{PAD}\" y=\"71\">{}</text>\n", esc(&f)));
    }
    // Boxes, with the path of names for tooltips (from the root, when focused).
    let off = g.focus.len();
    let mut path: Vec<&str> = std::iter::once("all").chain(g.focus.iter().map(String::as_str)).collect();
    for b in &boxes {
        path.truncate(b.depth + off);
        if b.depth > 0 || off == 0 {
            path.push(&b.node.name);
        }
        let y = graph_top + b.depth as f64 * ROW;
        let marker = b.depth + off > 0 && is_marker(&b.node.name);
        let fill = if marker {
            rgb(Kind::Unused.fill())
        } else if g.diff {
            diff_fill(b.node)
        } else {
            rgb(Kind::of(&b.node.name, b.depth + off).fill())
        };
        let shown_path = if path.len() == 1 { "all".to_string() } else { path[1..].join(" \u{203a} ") };
        o.push_str(&format!("<g><title>{}</title>", esc(&tooltip(g, b.node, &shown_path))));
        let bw = (b.w - 1.0).max(0.5);
        o.push_str(&format!(
            "<rect x=\"{:.1}\" y=\"{y:.0}\" width=\"{bw:.1}\" height=\"{BOX}\" rx=\"2\" fill=\"{fill}\"/>",
            b.x
        ));
        if g.diff && !marker && b.depth + off > 0 && (b.node.base <= 0.0 || b.node.new <= 0.0) {
            o.push_str(&format!(
                "<rect x=\"{:.1}\" y=\"{y:.0}\" width=\"{bw:.1}\" height=\"{BOX}\" rx=\"2\" fill=\"url(#only)\"/>",
                b.x
            ));
        }
        if marker {
            // Near-white, dotted outline, `∅` (merged: `∅74`) instead of a name.
            o.push_str(&format!(
                "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.0}\" rx=\"1.5\" fill=\"none\" stroke=\"#8a877c\" stroke-width=\"1\" stroke-dasharray=\"1.5 1.5\"/>",
                b.x + 0.5,
                y + 0.5,
                (bw - 1.0).max(0.5),
                BOX - 1.0
            ));
            let glyph = if b.node.members.is_empty() { "\u{2205}".to_string() } else { format!("\u{2205}{}", b.node.members.len()) };
            if b.w >= 6.0 {
                o.push_str(&format!(
                    "<text x=\"{:.1}\" y=\"{:.0}\" text-anchor=\"middle\" style=\"font-size:{}px;fill:#6b685f;font-family:{MONO}\">{}</text>",
                    b.x + bw / 2.0,
                    y + 13.0,
                    if b.w >= 10.0 { 11 } else { 8 },
                    esc(&glyph)
                ));
            }
            o.push_str("</g>\n");
            continue;
        }
        let chars = ((b.w - 8.0) / CHAR_W).floor().max(0.0) as usize;
        let only_markers = {
            let (k, kv) = marked_px(b.node, g.diff);
            k > 0.0 && kv >= b.node.span(g.diff) - 1e-9
        };
        let value = if b.depth == 0 && off == 0 {
            root_value(g)
        } else if only_markers {
            "\u{2205}".to_string()
        } else {
            value_text(g, b.node)
        };
        // A focused top row says it is not the root: `… › # Sanity Singletons`.
        let name = if b.depth == 0 && off > 0 { format!("\u{2026} \u{203a} {}", b.node.name) } else { b.node.name.clone() };
        let text = label(&name, &value, chars);
        if !text.is_empty() {
            o.push_str(&format!("<text class=\"l\" x=\"{:.1}\" y=\"{:.0}\">{}</text>", b.x + 4.0, y + 13.0, esc(&text)));
        }
        o.push_str("</g>\n");
    }
    footer(g, &mut o, footer_top, w);
    o.push_str("</svg>\n");
    o
}

/// Header height: one more line when focused.
fn header_h(g: &Graph) -> f64 {
    if g.focus.is_empty() {
        HEADER
    } else {
        HEADER + 20.0
    }
}

/// `focus: skill:x › SKILL.md (2.1% of the whole graph)` when the graph starts below the root.
pub fn focus_text(g: &Graph) -> Option<String> {
    if g.focus.is_empty() {
        return None;
    }
    let share = g.top().span(g.diff) / g.root.span(g.diff).max(f64::MIN_POSITIVE) * 100.0;
    let share = if share < 9.95 { format!("{share:.1}") } else { format!("{share:.0}") };
    Some(format!("focus: {} ({share}% of the whole graph)", g.focus.join(" \u{203a} ")))
}

/// The root box's value: the total, and for a diff the change.
fn root_value(g: &Graph) -> String {
    let r = &g.root;
    if g.diff {
        format!("{} \u{2192} {} ({})", compact(g.v(r.base)), compact(g.v(r.new)), pct(r.base, r.new))
    } else {
        compact(g.v(r.new))
    }
}

/// `main → pr · steering tokens per session: 18,894 → 16,371 (−13%)`.
pub fn subtitle(g: &Graph) -> String {
    let r = &g.root;
    if g.diff {
        format!(
            "{} \u{2192} {} \u{b7} {}: {} \u{2192} {} ({})",
            g.names.0,
            g.names.1,
            g.measured(),
            full(g.v(r.base)),
            full(g.v(r.new)),
            pct(r.base, r.new)
        )
    } else {
        format!("{}: {}", g.measured(), full(g.v(r.new)))
    }
}

/// The session counts: `main: 5 sessions · pr: 5 sessions`, `12 sessions`, `static view`.
pub fn sessions_text(g: &Graph) -> String {
    let n = |s: Option<u64>| match s {
        Some(1) => "1 session".to_string(),
        Some(n) => format!("{n} sessions"),
        None => "static view".to_string(),
    };
    if g.diff {
        format!("{}: {} \u{b7} {}: {}", g.names.0, n(g.sessions.0), g.names.1, n(g.sessions.1))
    } else {
        n(g.sessions.1)
    }
}

/// Approximate width of sans text, px (generous, so items never overlap).
fn sans_w(s: &str, px: f64) -> f64 {
    s.chars().count() as f64 * px * 0.56
}

/// One entry of the footer's key: a swatch (fill, hatched) and its text, or text alone.
struct Key {
    swatch: Option<(String, bool)>,
    text: String,
}

impl Key {
    fn width(&self) -> f64 {
        sans_w(&self.text, 12.0) + if self.swatch.is_some() { 19.0 } else { 0.0 } + 16.0
    }
}

/// The footer's key entries.
fn keys(g: &Graph) -> Vec<Key> {
    let k = |fill: (u8, u8, u8), hatch: bool, text: String| Key { swatch: Some((rgb(fill), hatch)), text };
    let mut v = kind_keys(g, &k);
    // Before the closing sentence: the markers, `∅ never opened: 3 files`.
    if !g.markers.is_empty() {
        let n = |b: usize, n: usize| if g.diff && b != n { format!("{b} \u{2192} {n}") } else { n.max(b).to_string() };
        let parts: Vec<String> = g
            .markers
            .iter()
            .map(|(what, b, c)| {
                let noun = if what == "invoked" { "skill" } else { "file" };
                format!("never {what}: {} {noun}{}", n(*b, *c), if (*b).max(*c) == 1 { "" } else { "s" })
            })
            .collect();
        let at = v.len() - 1;
        v.insert(at, k(Kind::Unused.fill(), false, format!("\u{2205} {}", parts.join(" \u{b7} "))));
    }
    // `tokens` is exposure (what entered context), not what it cost while it stayed there.
    if g.sample == "tokens" && g.has_weighted_cost && (g.sessions.0.is_some() || g.sessions.1.is_some()) {
        v.push(Key { swatch: None, text: "Exposure, not residency: --sample weighted_cost for the cost in context.".into() });
    }
    v
}

/// The colour key proper, ending in a sentence on width.
fn kind_keys(g: &Graph, k: &dyn Fn((u8, u8, u8), bool, String) -> Key) -> Vec<Key> {
    if g.diff {
        let (b, n) = (&g.names.0, &g.names.1);
        let unit = g.unit();
        vec![
            k(mix(BLUE[0], BLUE[1], 0.6), false, format!("fewer {unit} in {n} than {b}")),
            k(mix(ORANGE[0], ORANGE[1], 0.6), false, format!("more {unit} in {n}")),
            k(GRAY, false, "unchanged".into()),
            k(BLUE[1], true, format!("only in {b}")),
            k(ORANGE[1], true, format!("only in {n}")),
            Key {
                swatch: None,
                text: format!("Deeper = larger change. Width = the larger of {b} and {n}, so removed and added text both show."),
            },
        ]
    } else {
        let mut v: Vec<Key> = [
            (Kind::Group, "skill / group"),
            (Kind::File, "file"),
            (Kind::Heading, "heading"),
            (Kind::Item, "item"),
            (Kind::Reference, "reference"),
        ]
        .into_iter()
        .map(|(kind, t)| k(kind.fill(), false, t.into()))
        .collect();
        v.push(Key { swatch: None, text: format!("Width = {}.", g.measured()) });
        v
    }
}

/// The key entries placed in lines `(x, line, key)`, wrapping at `w`; and the line count.
fn place(keys: Vec<Key>, w: f64) -> (Vec<(f64, usize, Key)>, usize) {
    let mut out = Vec::new();
    let (mut x, mut line) = (PAD, 0);
    for k in keys {
        let kw = k.width();
        if x > PAD && x + kw - 16.0 > w - PAD {
            x = PAD;
            line += 1;
        }
        out.push((x, line, k));
        x += kw;
    }
    (out, line + 1)
}

/// Footer height for `g`.
fn footer_h(g: &Graph) -> f64 {
    let (_, lines) = place(keys(g), f64::from(g.width));
    FOOTER + (lines - 1) as f64 * KEY_LINE
}

/// Extra height per wrapped key line.
const KEY_LINE: f64 = 20.0;

fn footer(g: &Graph, o: &mut String, top: f64, w: f64) {
    let h = footer_h(g);
    o.push_str(&format!(
        "<rect x=\"0\" y=\"{top:.0}\" width=\"{w:.0}\" height=\"{h:.0}\" fill=\"#f1efe8\"/><line x1=\"0\" x2=\"{w:.0}\" y1=\"{top:.0}\" y2=\"{top:.0}\" stroke=\"#dedbd1\"/>\n"
    ));
    let y1 = top + 22.0;
    let brand = format!("aptitude v{}", env!("CARGO_PKG_VERSION"));
    o.push_str(&format!("<text class=\"b\" x=\"{PAD}\" y=\"{y1:.0}\">{}</text>\n", esc(&brand)));
    let x = PAD + sans_w(&brand, 13.0) + 14.0;
    o.push_str(&format!(
        "<text class=\"f\" x=\"{x:.0}\" y=\"{y1:.0}\">{}</text>\n",
        esc(&if g.sessions == (None, None) || (g.counts && !g.diff) {
            g.measured()
        } else {
            format!("{} \u{b7} {}", g.measured(), sessions_text(g))
        })
    ));
    if w >= 900.0 {
        o.push_str(&format!(
            "<text class=\"f\" x=\"{:.0}\" y=\"{y1:.0}\" text-anchor=\"end\">github.com/tatimblin/aptitude</text>\n",
            w - PAD
        ));
    }
    let (placed, _) = place(keys(g), w);
    for (x, line, k) in placed {
        let y = top + 44.0 + line as f64 * KEY_LINE;
        let mut tx = x;
        if let Some((fill, hatch)) = &k.swatch {
            o.push_str(&format!("<rect x=\"{x:.0}\" y=\"{:.0}\" width=\"14\" height=\"12\" rx=\"2\" fill=\"{fill}\"/>", y - 10.0));
            if *hatch {
                o.push_str(&format!(
                    "<rect x=\"{x:.0}\" y=\"{:.0}\" width=\"14\" height=\"12\" rx=\"2\" fill=\"url(#only)\"/>",
                    y - 10.0
                ));
            }
            tx += 19.0;
        }
        o.push_str(&format!("<text class=\"f\" x=\"{tx:.0}\" y=\"{y:.0}\">{}</text>\n", esc(&k.text)));
    }
}
