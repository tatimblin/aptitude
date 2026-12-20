//! Flame graph tests on small synthetic profiles.

use super::svg::{self, compact, fit, label, pct};
use super::*;
use crate::profile::pprof::{Builder, TOKENS};

/// A profile of `skill:x › skills/x/SKILL.md › # X › <heading>` stacks with `values`, over
/// `sessions` sessions (`None`: the static view), labeled `variant` and `task=demo`.
fn profile(variant: &str, sessions: Option<u64>, values: &[(&str, i64)]) -> Pprof {
    let mut b = Builder::new();
    b.set_extra(&[("task".into(), "demo".into()), ("variant".into(), variant.into())]);
    let f = "skills/x/SKILL.md";
    let root = b.frame("skill:x", "", 0, 0);
    let file = b.frame(f, f, 1, 1);
    let h1 = b.frame("# X", f, 1, 1);
    for (i, (name, v)) in values.iter().enumerate() {
        let h = b.frame(name, f, 2 + i as i64, 2 + i as i64);
        b.add(&[root, file, h1, h], TOKENS, *v);
    }
    let comment = match sessions {
        Some(n) => format!("aptitude 0.0.0 profile: {n} sessions ({n} user, 0 runs, 0 other projects); tokens are estimates"),
        None => "aptitude 0.0.0 profile: static view (tokens x 1); tokens are estimates".into(),
    };
    decode(&b.encode(&comment, 0)).unwrap()
}

const LONG: &str = "## A heading long enough that no box in a narrow image can hold it whole";

fn base() -> Pprof {
    profile("main", Some(2), &[("## Keep", 100), ("## Gone", 60), (LONG, 40)])
}

fn new() -> Pprof {
    profile("pr", Some(2), &[("## Keep", 100), ("## Added", 40), (LONG, 20)])
}

/// The node at `path` (names below the root).
fn at<'a>(n: &'a Node, path: &[&str]) -> &'a Node {
    path.iter().fold(n, |n, p| n.children.iter().find(|c| c.name == *p).unwrap_or_else(|| panic!("no {p} in {}", n.name)))
}

const HEAD: [&str; 3] = ["skill:x", "skills/x/SKILL.md", "# X"];

fn under(name: &str) -> Vec<&str> {
    let mut v = HEAD.to_vec();
    v.push(name);
    v
}

#[test]
fn single_profile_is_per_session_with_shown_names() {
    let g = graph(None, &new(), &Opts::default()).unwrap();
    assert!(!g.diff && g.per_session);
    assert_eq!(g.root.name, "all");
    // Shielded `SKILL․md` is shown as `SKILL.md`; values are per session (÷ 2).
    let h = at(&g.root, &HEAD);
    assert_eq!(h.new, 80.0);
    assert_eq!(at(&g.root, &under("## Keep")).new, 50.0);
    assert_eq!(g.root.span(false), 80.0);
    // Children widest first.
    let names: Vec<&str> = h.children.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["## Keep", "## Added", LONG]);
    assert_eq!(g.title, "demo");
    assert_eq!(g.measured(), "estimated steering tokens per session");
}

#[test]
fn diff_width_is_the_larger_side_and_colour_the_change() {
    let g = graph(Some(&base()), &new(), &Opts::default()).unwrap();
    assert!(g.diff);
    assert_eq!(g.names, ("main".to_string(), "pr".to_string()));
    let keep = at(&g.root, &under("## Keep"));
    let gone = at(&g.root, &under("## Gone"));
    let added = at(&g.root, &under("## Added"));
    let long = at(&g.root, &under(LONG));
    assert_eq!((keep.base, keep.new), (50.0, 50.0));
    assert_eq!((gone.base, gone.new), (30.0, 0.0));
    assert_eq!((added.base, added.new), (0.0, 20.0));
    // Unchanged once, removed at its base size, added at its new size, shrunk at its base.
    assert_eq!(keep.span(true), 50.0);
    assert_eq!(gone.span(true), 30.0);
    assert_eq!(added.span(true), 20.0);
    assert_eq!(long.span(true), 20.0);
    assert_eq!(g.root.span(true), 120.0);
    assert_eq!((g.root.base, g.root.new), (100.0, 80.0));
    // Blue = fewer, orange = more, gray = unchanged; deeper for a larger change.
    let (k, gn, a, l) = (svg::diff_fill(keep), svg::diff_fill(gone), svg::diff_fill(added), svg::diff_fill(long));
    assert_eq!(k, "#e0dfda", "unchanged is gray");
    assert_eq!(gn, "#548dd4", "removed is the deepest blue");
    assert_eq!(a, "#ec8c3e", "added is the deepest orange");
    assert_ne!(l, gn, "halved is a lighter blue");
    assert!(l.starts_with('#') && l != k);
}

#[test]
fn svg_has_header_boxes_tooltips_and_footer() {
    let out = render(Some(&base()), &new(), &Opts::default()).unwrap();
    assert!(out.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1400\""), "{}", &out[..80]);
    assert!(!out.contains("<script") && !out.contains("href="), "self-contained");
    assert!(out.contains("<title>demo</title>"));
    assert!(out.contains("main \u{2192} pr \u{b7} estimated steering tokens per session: 100 \u{2192} 80 (\u{2212}20%)"), "{out}");
    // A box: tooltip with the path and both sides, then the rect and its label.
    assert!(out.contains("<title>skill:x \u{203a} skills/x/SKILL.md \u{203a} # X \u{203a} ## Gone\nmain: 30 tokens\npr: 0 tokens\nchange: \u{2212}30 (\u{2212}100%) (only in main)</title>"), "{out}");
    assert!(out.contains(">## Gone\u{a0}\u{a0}30 \u{2192} 0</text>"), "{out}");
    assert!(out.contains(">## Keep\u{a0}\u{a0}50</text>"), "unchanged shows its size");
    assert!(out.contains("fill=\"url(#only)\""), "one-sided boxes are hatched");
    // Footer: version, what is measured, sessions per side, the colour key.
    assert!(out.contains(&format!(">aptitude v{}</text>", env!("CARGO_PKG_VERSION"))));
    assert!(out.contains("estimated steering tokens per session \u{b7} main: 2 sessions \u{b7} pr: 2 sessions"));
    for key in ["fewer tokens in pr than main", "more tokens in pr", "unchanged", "only in main", "only in pr", "Width = the larger of main and pr"] {
        assert!(out.contains(key), "key: {key}");
    }
    // Deterministic.
    assert_eq!(out, render(Some(&base()), &new(), &Opts::default()).unwrap());
}

#[test]
fn labels_are_cut_with_an_ellipsis_to_fit() {
    assert_eq!(fit("abcdef", 6), "abcdef");
    assert_eq!(fit("abcdefg", 6), "abcde…");
    assert_eq!(label("## Keep", "50", 40), "## Keep\u{a0}\u{a0}50");
    assert_eq!(label("## Keep", "50", 8), "## Keep", "the value goes first");
    assert_eq!(label("## Keep", "50", 5), "## K…");
    assert_eq!(label("## Keep", "50", 3), "", "too narrow for any text");
    let narrow = render(Some(&base()), &new(), &Opts { width: 600, ..Default::default() }).unwrap();
    let texts: Vec<&str> = narrow.split("<text class=\"l\"").skip(1).map(|t| &t[t.find('>').unwrap() + 1..t.find("</text>").unwrap()]).collect();
    assert!(texts.iter().any(|t| t.starts_with("## A head") && t.ends_with('…')), "{texts:?}");
    // The full name stays in the tooltip.
    assert!(narrow.contains(&format!("\u{203a} {LONG}\n")));
}

#[test]
fn single_footer_has_the_kind_key_and_session_count() {
    let out = render(None, &new(), &Opts::default()).unwrap();
    assert!(out.contains("estimated steering tokens per session \u{b7} 2 sessions"));
    assert!(out.contains(">heading</text>") && out.contains(">reference</text>"));
    assert!(!out.contains("url(#only)\"/><text"), "no hatched boxes without a base");
}

#[test]
fn without_session_counts_values_are_totals() {
    let s = profile("pr", None, &[("## Keep", 100)]);
    let g = graph(None, &s, &Opts::default()).unwrap();
    assert!(!g.per_session);
    assert_eq!(g.root.new, 100.0);
    assert_eq!(g.measured(), "estimated steering tokens, static view (each file once)");
    assert_eq!(svg::sessions_text(&g), "static view");
    // A diff where one side has no count is not normalized either.
    let d = graph(Some(&s), &new(), &Opts::default()).unwrap();
    assert!(!d.per_session);
    assert_eq!(d.root.new, 160.0);
    assert_eq!(d.measured(), "estimated steering tokens, totals");
}

#[test]
fn names_and_title_come_from_labels_or_options() {
    let opts = Opts { title: Some("T".into()), names: Some(("before".into(), "after".into())), ..Default::default() };
    let g = graph(Some(&base()), &new(), &opts).unwrap();
    assert_eq!((g.title.as_str(), g.names.0.as_str(), g.names.1.as_str()), ("T", "before", "after"));
    // Tests that differ in one path part name the sides by it; the title is the stem.
    let t = |test: &str| {
        let mut p = profile("same", Some(1), &[("## Keep", 1)]);
        for s in &mut p.samples {
            s.labels.retain(|(k, _)| k != "task");
            s.labels.push(("test".into(), test.into()));
        }
        p
    };
    let (a, b) = (t("tests/before/full-loop.aptitude.yaml"), t("tests/after/full-loop.aptitude.yaml"));
    assert_eq!(names_of(&a, &b), ("before".to_string(), "after".to_string()));
    let g = graph(Some(&a), &b, &Opts::default()).unwrap();
    assert_eq!(g.title, "full-loop");
    // No labels at all: base / new, titled by the skill.
    let mut bare = new();
    bare.samples.iter_mut().for_each(|s| s.labels.clear());
    assert_eq!(names_of(&bare, &bare), ("base".to_string(), "new".to_string()));
    assert_eq!(graph(None, &bare, &Opts::default()).unwrap().title, "x");
}

#[test]
fn unknown_sample_type_is_an_error() {
    let e = graph(None, &new(), &Opts { sample: "nope".into(), ..Default::default() }).unwrap_err().to_string();
    assert!(e.contains("no sample type `nope`") && e.contains("tokens"), "{e}");
}

#[test]
fn display_names_drop_shields_and_colour_keys() {
    assert_eq!(display_name("skills/x/SKILL\u{2024}md"), "skills/x/SKILL.md");
    assert_eq!(display_name("m181/opus\u{2024}requested"), "opus.requested");
    assert_eq!(display_name("a\u{2236}\u{2236}b \u{2215}v2"), "a::b /v2");
}

#[test]
fn numbers_read_short() {
    assert_eq!(compact(845.0), "845");
    assert_eq!(compact(5400.0), "5.4k");
    assert_eq!(compact(4150.0), "4.15k");
    assert_eq!(compact(18_894.0), "18.9k");
    assert_eq!(compact(1_200_000.0), "1.2M");
    assert_eq!(compact(2.5), "2.5");
    assert_eq!(compact(-2523.0), "\u{2212}2.52k");
    assert_eq!(pct(18_894.0, 16_371.0), "\u{2212}13%");
    assert_eq!(pct(100.0, 102.0), "+2.0%");
    assert_eq!(pct(0.0, 5.0), "new");
    assert_eq!(pct(5.0, 5.0), "0%");
}

#[test]
fn sibling_paths_keep_the_extension() {
    let p = std::path::Path::new("out/fg.svg");
    assert_eq!(sibling(p, "arm-as_is"), std::path::Path::new("out/fg.arm-as_is.svg"));
}

#[test]
fn diff_collapses_unchanged_and_focuses_on_the_change() {
    let n = |name: &str, base: f64, new: f64, children: Vec<Node>| Node { name: name.into(), base, new, children, ..Default::default() };
    // `big` is unchanged (its children collapse); the change is all under `small › s`.
    let root = n(
        "all",
        1010.0,
        1015.0,
        vec![
            n("big", 1000.0, 1000.0, vec![n("b1", 600.0, 600.0, vec![]), n("b2", 400.0, 400.0, vec![])]),
            n("small", 10.0, 15.0, vec![n("s", 10.0, 15.0, vec![n("s1", 10.0, 5.0, vec![]), n("s2", 0.0, 10.0, vec![])])]),
        ],
    );
    assert!(!root.children[0].changed_below());
    assert_eq!(root.focus_path(), ["small", "s"]);
    assert_eq!(focus_of(&root), ["small", "s"], "2% of the root: focus");
    let draw = |full: bool| {
        let mut g = graph(Some(&base()), &new(), &Opts { full, ..Default::default() }).unwrap();
        g.root = root.clone();
        g.focus = if full { Vec::new() } else { focus_of(&g.root) };
        svg::svg(&g)
    };
    let focused = draw(false);
    assert!(focused.contains("focus: small \u{203a} s (2.0% of the whole graph)"), "{focused}");
    assert!(focused.contains(">\u{2026} \u{203a} s\u{a0}\u{a0}10 \u{2192} 15 (+50%)<"), "the top row says it is zoomed: {focused}");
    assert!(!focused.contains(">big") && !focused.contains(">b1"));
    assert!(focused.contains("10 \u{2192} 5 (\u{2212}50%)") && focused.contains("0 \u{2192} 10<"), "one-side boxes show no %");
    // Unfocused (a change spanning most of the root): unchanged boxes draw no children.
    let mut g = graph(Some(&base()), &new(), &Opts::default()).unwrap();
    g.root = root.clone();
    g.focus = Vec::new();
    let collapsed = svg::svg(&g);
    assert!(!collapsed.contains("focus:") && collapsed.contains(">big") && !collapsed.contains(">b1"));
    let full = draw(true);
    assert!(full.contains(">b1") && !full.contains("focus:"));
    // A change spanning a quarter or more of the root is not focused.
    let wide = n("all", 30.0, 40.0, vec![n("a", 20.0, 20.0, vec![]), n("b", 10.0, 20.0, vec![n("c", 10.0, 20.0, vec![])])]);
    assert_eq!(wide.focus_path(), ["b", "c"]);
    assert!(focus_of(&wide).is_empty());
}

#[test]
fn labels_cut_the_name_and_keep_the_value() {
    let v = "1.2k \u{2192} 900 (\u{2212}25%)";
    // 8 characters of the name fit beside the value: keep the value.
    let l = label("## A long section heading", v, 8 + 2 + v.chars().count());
    assert_eq!(l, format!("## A lo\u{2026}\u{a0}\u{a0}{v}"));
    // Fewer: the name alone, cut.
    let name = "## A long section heading that runs on";
    let l = label(name, v, 7 + 2 + v.chars().count());
    assert!(!l.contains(v) && l.ends_with('\u{2026}'), "{l}");
}

/// A profile of `actions` counts on two items, over `sessions` sessions.
fn counts(variant: &str, sessions: u64, a: i64, b: i64) -> Pprof {
    use crate::profile::pprof::ACTIONS;
    let mut b_ = Builder::new();
    b_.set_extra(&[("task".into(), "demo".into()), ("variant".into(), variant.into())]);
    let f = "CLAUDE.md";
    let root = b_.frame("loaded", "", 0, 0);
    let file = b_.frame(f, f, 1, 1);
    for (i, (name, v)) in [("Run the tests", a), ("Use make", b)].iter().enumerate() {
        let item = b_.frame(name, f, 2 + i as i64, 2 + i as i64);
        b_.add(&[root, file, item], ACTIONS, *v);
    }
    let comment = format!("aptitude 0.0.0 profile: {sessions} sessions ({sessions} user, 0 runs, 0 other projects)");
    decode(&b_.encode(&comment, 0)).unwrap()
}

#[test]
fn counts_are_whole_totals_and_a_base_with_other_sessions_is_scaled() {
    let opts = Opts { sample: "actions".into(), ..Default::default() };
    let g = graph(None, &counts("pr", 5, 1, 3), &opts).unwrap();
    assert!(g.counts && !g.per_session);
    assert_eq!(g.root.new, 4.0, "a total, not 0.8 per session");
    assert_eq!(g.measured(), "tool calls traced to a steering line, total over 5 sessions");
    let out = svg::svg(&g);
    assert!(out.contains(">Run the tests\u{a0}\u{a0}1<") && !out.contains("0.2"), "{out}");
    // 2 sessions of main vs 4 of pr: main is scaled to 4 sessions, and the subtitle says so.
    let d = graph(Some(&counts("main", 2, 1, 2)), &counts("pr", 4, 2, 4), &opts).unwrap();
    assert!(d.scaled_base);
    assert_eq!((d.root.base, d.root.new), (6.0, 6.0));
    assert_eq!(d.measured(), "tool calls traced to a steering line, totals (main scaled to 4 sessions)");
    // Same session counts: plain totals.
    let same = graph(Some(&counts("main", 4, 1, 2)), &counts("pr", 4, 2, 4), &opts).unwrap();
    assert!(!same.scaled_base && same.measured().ends_with(", totals"));
}

#[test]
fn the_profile_says_what_it_measures() {
    let p = new();
    assert!(p.comments.iter().any(|c| c == "measure:dispatches=subagent dispatches"), "{:?}", p.comments);
    assert_eq!(p.sessions(), Some(2), "measure lines do not read as a session count");
    // A profile without `measure:` lines (another tool's, or an older aptitude's) falls back
    // to the type and unit.
    let mut old = new();
    old.comments.retain(|c| !c.starts_with("measure:"));
    let g = graph(None, &old, &Opts::default()).unwrap();
    assert_eq!(g.measured(), "tokens per session");
    let g = graph(None, &old, &Opts { sample: "weighted_cost".into(), ..Default::default() }).unwrap();
    assert_eq!(g.measured(), "weighted cost (tokens) per session");
}

#[test]
fn effect_is_refused() {
    let e = graph(None, &new(), &Opts { sample: "effect".into(), ..Default::default() }).unwrap_err().to_string();
    assert!(e.contains("not additive") && e.contains("run --stats"), "{e}");
}

#[test]
fn the_tokens_footer_points_at_weighted_cost() {
    let out = render(None, &new(), &Opts::default()).unwrap();
    assert!(out.contains("--sample weighted_cost"));
    let s = profile("pr", None, &[("## Keep", 100)]);
    assert!(!render(None, &s, &Opts::default()).unwrap().contains("--sample weighted_cost"), "not in the static view");
}

#[test]
fn title_is_the_repo_unless_skills_dominate() {
    // `repo` label: `<repo>: steering`, under `task` and `test`.
    let mut p = new();
    for s in &mut p.samples {
        s.labels.retain(|(k, _)| k != "task");
        s.labels.push(("repo".into(), "whois".into()));
    }
    assert_eq!(graph(None, &p, &Opts::default()).unwrap().title, "whois: steering");
    // No labels: a codebase profile (mostly `loaded`) is `steering`, not its skills.
    let mut b = Builder::new();
    let loaded = b.frame("loaded", "", 0, 0);
    let md = b.frame("CLAUDE.md", "CLAUDE.md", 1, 1);
    b.add(&[loaded, md], TOKENS, 900);
    let sk = b.frame("skill:x", "", 0, 0);
    b.add(&[sk], TOKENS, 100);
    let codebase = decode(&b.encode("aptitude 0.0.0 profile: static view", 0)).unwrap();
    assert_eq!(graph(None, &codebase, &Opts::default()).unwrap().title, "steering");
}

#[test]
fn unused_file_markers_merge_and_are_pinned() {
    let mut b = Builder::new();
    let sk = b.frame("skill:x", "", 0, 0);
    let md = b.frame("skills/x/SKILL.md", "skills/x/SKILL.md", 1, 1);
    b.add(&[sk, md], TOKENS, 10_000);
    for i in 0..12 {
        let f = format!("skills/x/references/r{i}.md");
        let ff = b.frame(&f, &f, 1, 1);
        let m = b.frame("(not opened)", &f, 1, 1);
        b.add(&[sk, ff, m], TOKENS, 1);
    }
    let p = decode(&b.encode("aptitude 0.0.0 profile: 3 sessions (3 user, 0 runs, 0 other projects)", 0)).unwrap();
    let g = graph(None, &p, &Opts::default()).unwrap();
    let skill = &g.root.children[0];
    let merged = skill.children.iter().find(|c| c.name == "(not opened: 12 files)").expect("merged");
    assert_eq!(merged.members.len(), 12);
    assert_eq!(g.markers, [("opened".to_string(), 0, 12)]);
    let out = svg::svg(&g);
    assert!(out.contains(">\u{2205}12</text>"), "pinned wide enough to show the count");
    assert!(out.contains("stroke-dasharray") && out.contains("\u{2205} never opened: 12 files"), "dotted, and counted in the footer");
}
