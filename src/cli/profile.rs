//! `aptitude profile`: what steering costs (static view) and, from session logs, what the
//! agent actually uses.

use std::path::{Path, PathBuf};

use crate::profile::collect::{self, Sources};
use crate::profile::measure::{self, Context};
use crate::profile::findings::{self, Findings};
use crate::profile::render::{self, ChargedText, HotLines};
use crate::profile::session::Session;
use crate::profile::{annotate, attrib, attrib::Labels, collect::Gathered, flame, pprof, Profile};
use std::collections::BTreeMap;
use crate::steering;

/// Arguments of `aptitude profile`.
#[derive(clap::Args, Debug, Clone, Default)]
#[command(group(clap::ArgGroup::new("export").multiple(true).args(["pprof", "flamegraph"])))]
pub struct ProfileArgs {
    /// Repo root (default: the enclosing git repo, else the current directory)
    pub path: Option<PathBuf>,

    /// Read these session files (glob) instead of the repo's Claude Code project dirs
    #[arg(long, value_name = "GLOB", conflicts_with = "runs")]
    pub sessions: Option<String>,

    /// Only aptitude runs (ledger, or the fallback scan)
    #[arg(long)]
    pub runs: bool,

    /// Only logs modified within this long (e.g. 14d, 12h, 2w)
    #[arg(long, value_name = "DURATION")]
    pub since: Option<String>,

    /// List every steering file (path, kind, load, tokens, items, and use when measured),
    /// after the full findings
    #[arg(long)]
    pub files: bool,

    /// Print the profile summary as JSON (with --annotate: the annotation as JSON)
    #[arg(long)]
    pub json: bool,

    /// Also scan every other project's session logs for invocations of this repo's skills
    /// (installed or symlinked): skill invocations and skill-file opens only, counted in
    /// aggregate; no prompt text is kept or printed
    #[arg(long)]
    pub installed: bool,

    /// With --installed: name the projects
    #[arg(long, requires = "installed")]
    pub show_projects: bool,

    /// Also write a pprof profile (gzipped protobuf) to this file: skill › file › headings ›
    /// item stacks; open with `go tool pprof -http=: FILE` from the repo root
    #[arg(long, value_name = "FILE")]
    pub pprof: Option<PathBuf>,

    /// With --pprof: also write the static profile of the steering at git REF
    /// (`<stem>.base.pb.gz`) and of the working tree (`<stem>.static.pb.gz`), for
    /// `go tool pprof -diff_base`; with --flamegraph, their diff as `<stem>.static.svg`
    #[arg(long, value_name = "REF", requires = "export")]
    pub pprof_base: Option<String>,

    /// With --pprof: also write one profile per value of this session label
    /// (origin, test, arm, model, steering_hash, or a --label key) as
    /// `<stem>.<label>-<value>.pb.gz`; with --flamegraph, one image per value
    /// (`<stem>.<label>-<value>.svg`) and the diffs worth drawing (`<stem>.<label>-<a>-vs-<b>.svg`)
    #[arg(long, value_name = "LABEL", requires = "export")]
    pub pprof_split: Option<String>,

    /// With --pprof or --flamegraph: a string label on every sample (repeatable), e.g.
    /// `--label variant=before`; tell two profiles apart once merged (`go tool pprof
    /// -tagroot=variant A.pb.gz B.pb.gz`); `variant` and `task` also name a flame graph's
    /// sides and title. Keys aptitude sets itself (origin, test, arm, model, ...) are refused
    #[arg(long = "label", value_name = "KEY=VALUE", requires = "export")]
    pub labels: Vec<String>,

    /// Also write a flame graph of the profile as an SVG image: the same stacks as --pprof,
    /// drawn by aptitude with a title, the totals and a footer (version, what is measured,
    /// session counts), for a PR or a README
    #[arg(long, value_name = "FILE.svg")]
    pub flamegraph: Option<PathBuf>,

    /// With --flamegraph: draw the diff against this pprof profile (one --pprof wrote, e.g.
    /// from the base branch's checkout): width the larger side, colour the change
    #[arg(long, value_name = "PROFILE", requires = "flamegraph")]
    pub flamegraph_base: Option<PathBuf>,

    /// With --flamegraph: the sample type to draw (default tokens; any --pprof type, e.g.
    /// dispatches, subagent_tokens, actions)
    #[arg(long, value_name = "TYPE", requires = "flamegraph")]
    pub flamegraph_sample: Option<String>,

    /// With --flamegraph: image width in px (default 1400)
    #[arg(long, value_name = "PX", requires = "flamegraph")]
    pub flamegraph_width: Option<u32>,

    /// With --flamegraph: the title (default: the `task` label, else the test, else the skill)
    #[arg(long, value_name = "TEXT", requires = "flamegraph")]
    pub flamegraph_title: Option<String>,

    /// Annotate the steering diff since --base REF with what the agent did on each line:
    /// the subagent dispatches and tool calls of the --base-sessions (attributed against
    /// REF's text) beside those of the --sessions (against the working tree), as text, md (a
    /// GitHub `diff` block) or svg (a figure); with --json, as JSON; written to stdout
    #[arg(long, value_name = "FORMAT", num_args = 0..=1, require_equals = true, default_missing_value = "text",
          value_parser = ["text", "md", "svg"], requires = "base", conflicts_with = "files")]
    pub annotate: Option<String>,

    /// With --annotate: the git ref the steering changed from (the diff's old side)
    #[arg(long, value_name = "REF", requires = "annotate")]
    pub base: Option<String>,

    /// With --annotate: session files (glob) that ran on the --base steering (the "before"
    /// column); --sessions (or the default logs) are the "after" column
    #[arg(long, value_name = "GLOB", requires = "annotate")]
    pub base_sessions: Option<String>,

    /// Claude Code projects dir (default: ~/.claude/projects)
    #[arg(long, hide = true)]
    pub projects_dir: Option<PathBuf>,
}

/// The repo root for `start`: the nearest ancestor containing `.git`, else `start` itself.
pub fn repo_root(start: &Path) -> PathBuf {
    let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    start.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&start).to_path_buf()
}

/// Run `aptitude profile`; returns the exit code.
pub fn run(args: &ProfileArgs) -> anyhow::Result<i32> {
    let root = match &args.path {
        Some(p) => p.canonicalize().unwrap_or_else(|_| p.clone()),
        None => repo_root(&std::env::current_dir()?),
    };
    let scfg = crate::config::Config::find(&root)?.steering_config(&root);
    let model = steering::build(&root, &scfg)?;
    let skills = steering::discover::skills(&root)?;
    let since = args.since.as_deref().map(collect::parse_since).transpose()?;
    // No home dir means no logs: the static view.
    let projects = match &args.projects_dir {
        Some(p) => Some(p.clone()),
        None => crate::profile::session::default_projects_dir().ok(),
    };
    let (mut sessions, mut gathered) = match projects.clone() {
        Some(projects) => {
            let src = Sources {
                projects,
                user: !args.runs,
                runs: args.sessions.is_none(),
                sessions_glob: args.sessions.clone(),
                since,
                chars_per_token: scfg.chars_per_token,
            };
            collect::gather(&root, &src)
        }
        None => Default::default(),
    };
    if args.installed {
        if let Some(projects) = &projects {
            let (found, summary) =
                collect::installed(projects, &root, &skills, since, args.show_projects, scfg.chars_per_token);
            sessions.extend(found);
            gathered.installed = Some(summary);
        }
    }
    let ledger = crate::ledger::read(&root);
    let ctx = Context { root: &root, model: &model, skills: &skills, ledger: &ledger };
    if let (Some(format), Some(rev)) = (&args.annotate, &args.base) {
        anyhow::ensure!(
            !args.json || format == "text",
            "--annotate={format} --json: --json prints the annotation as JSON; drop ={format}"
        );
        let before = match (&args.base_sessions, &projects) {
            (Some(glob), Some(projects)) => {
                let src = Sources {
                    projects: projects.clone(),
                    user: true,
                    runs: false,
                    sessions_glob: Some(glob.clone()),
                    since,
                    chars_per_token: scfg.chars_per_token,
                };
                collect::gather(&root, &src).0
            }
            _ => vec![],
        };
        let a = annotation(&ctx, &scfg, rev, &before, &sessions)?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&a.json())?);
            return Ok(0);
        }
        print!(
            "{}",
            match format.as_str() {
                "md" => a.md(),
                "svg" => a.svg(),
                _ => a.text(),
            }
        );
        return Ok(0);
    }
    let profile = measure::measure(&ctx, &sessions, gathered);
    // Attribution onto steering lines (only when sessions were read): the findings, and the
    // share of tool calls traced to a line.
    let attribution = (!sessions.is_empty()).then(|| attrib::attribute(&ctx, &sessions));
    let hot = attribution.as_ref().map(HotLines::of);
    let charged = attribution.as_ref().map(ChargedText::of);
    let found: Option<Findings> = attribution.as_ref().map(|a| findings::build(&ctx, &profile, a));
    if args.pprof.is_some() || args.flamegraph.is_some() {
        let comment = match &charged {
            Some(c) => format!("{}; steering text entering context: {}", pprof::comment(&profile, hot.as_ref()), c.summary()),
            None => pprof::comment(&profile, hot.as_ref()),
        };
        write_exports(args, &ctx, &sessions, &profile, &comment, found.as_ref(), scfg.chars_per_token, &scfg)?;
    }
    let dispatches = attribution.as_ref().and_then(|a| render::Dispatches::of(a, &root, &skills));
    if args.json {
        let mut v = serde_json::to_value(&profile)?;
        if let Some(obj) = v.as_object_mut() {
            if let Some(h) = &hot {
                obj.insert("hot_lines".into(), serde_json::to_value(h)?);
            }
            if let Some(c) = &charged {
                obj.insert("charged_text".into(), serde_json::to_value(c)?);
            }
            if let Some(f) = &found {
                obj.insert("findings".into(), serde_json::to_value(f)?);
            }
            if let Some(d) = &dispatches {
                obj.insert("dispatches".into(), serde_json::to_value(d)?);
            }
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else if args.files {
        if let Some(f) = &found {
            println!("{}", findings::text(f, &profile, None));
        }
        print!("{}", render::files(&profile, &model));
    } else {
        print!("{}", render::text_charged(&profile, found.as_ref(), charged.as_ref()));
        if let Some(d) = &dispatches {
            print!("{}", d.text());
        }
    }
    Ok(0)
}

/// `--annotate`: the steering files changed since `rev`, with `before` attributed against
/// `rev`'s tree (extracted to a temp dir, as `lint --base` does) and `after` against the
/// working tree.
fn annotation(
    ctx: &Context,
    scfg: &steering::SteeringConfig,
    rev: &str,
    before: &[Session],
    after: &[Session],
) -> anyhow::Result<annotate::Annotation> {
    let (tree, base_model) = crate::lint::diff::build_base(ctx.root, rev, scfg)?;
    let base_skills = steering::discover::skills(&tree.root).unwrap_or_default();
    let base_ctx = Context { root: &tree.root, model: &base_model, skills: &base_skills, ledger: &[] };
    let steering: std::collections::BTreeSet<PathBuf> =
        ctx.model.sources.iter().chain(&base_model.sources).map(|s| s.path.clone()).collect();
    let files: Vec<annotate::FileDiff> = crate::lint::diff::changed_files(ctx.root, rev)?
        .into_iter()
        .filter(|p| steering.contains(p))
        .map(|p| annotate::FileDiff {
            old: std::fs::read_to_string(tree.root.join(&p)).unwrap_or_default(),
            new: std::fs::read_to_string(ctx.root.join(&p)).unwrap_or_default(),
            path: p.to_string_lossy().into_owned(),
        })
        .collect();
    let arm = |cx: &Context, ss: &[Session]| {
        let a = if ss.is_empty() { Default::default() } else { attrib::attribute(cx, ss) };
        annotate::ArmInput::of(a, ss.len(), annotate::in_context(cx, ss))
    };
    let short = &tree.sha[..tree.sha.len().min(7)];
    Ok(annotate::annotate(&format!("{rev} ({short})"), &files, &arm(&base_ctx, before), &arm(ctx, after)))
}

/// Label keys `--label` may not set: the group labels and the sample labels aptitude sets.
const RESERVED_LABELS: [&str; 12] = [
    "origin",
    "test",
    "arm",
    "model",
    "steering_hash",
    "agent",
    "requested_model",
    "subagent_model",
    "subagent_type",
    "n",
    "n_as_is",
    "repo",
];

/// The `--label key=value` pairs. Keys are letters, digits, `_` and `-`, not a key aptitude
/// sets itself ([`RESERVED_LABELS`]: `arm` is already `as_is` / `without_context` / … on runs).
pub fn parse_labels(raw: &[String]) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for r in raw {
        let Some((k, v)) = r.split_once('=') else {
            anyhow::bail!("--label {r}: expected KEY=VALUE");
        };
        let (k, v) = (k.trim(), v.trim());
        anyhow::ensure!(
            !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "--label {r}: the key must be letters, digits, `_` or `-`"
        );
        anyhow::ensure!(!v.is_empty(), "--label {r}: empty value");
        anyhow::ensure!(
            !RESERVED_LABELS.contains(&k),
            "--label {k}: aptitude sets `{k}` itself; pick another key (e.g. --label variant={v})"
        );
        anyhow::ensure!(out.insert(k.to_string(), v.to_string()).is_none(), "--label {k}: given twice");
    }
    Ok(out)
}

/// The sessions grouped by their labels (plus the `--label` pairs), each measured and
/// attributed. No sessions: one static group, labeled only by `extra`.
fn groups(ctx: &Context, sessions: &[Session], overall: &Profile, extra: &BTreeMap<String, String>) -> Vec<pprof::Group> {
    if sessions.is_empty() {
        let mut g = pprof::Group::unlabeled(overall.clone());
        if !extra.is_empty() {
            g.labels = Some(Labels { extra: extra.clone(), ..Default::default() });
        }
        return vec![g];
    }
    let mut by: BTreeMap<Labels, Vec<Session>> = BTreeMap::new();
    for s in sessions {
        let mut l = Labels::of(s);
        l.extra = extra.clone();
        by.entry(l).or_default().push(s.clone());
    }
    let mut installed_summary = overall.gathered.installed.clone();
    by.into_iter()
        .map(|(labels, ss)| {
            // The `--installed` summary belongs to one group only.
            let g = Gathered {
                installed: if labels.origin == "installed" { installed_summary.take() } else { None },
                ..Default::default()
            };
            let profile = measure::measure(ctx, &ss, g);
            let attrib = attrib::attribute(ctx, &ss);
            pprof::Group { labels: Some(labels), profile, attrib }
        })
        .collect()
}

/// The `--flamegraph-*` options.
fn flame_opts(args: &ProfileArgs) -> flame::Opts {
    flame::Opts {
        sample: args.flamegraph_sample.clone().unwrap_or_else(|| "tokens".into()),
        width: args.flamegraph_width.unwrap_or(flame::DEFAULT_WIDTH),
        title: args.flamegraph_title.clone(),
        names: None,
    }
}

/// Draw `new` (against `base`) to `path` and say so.
fn write_flame(path: &Path, base: Option<&flame::Pprof>, new: &flame::Pprof, opts: &flame::Opts) -> anyhow::Result<()> {
    std::fs::write(path, flame::render(base, new, opts)?)?;
    eprintln!("wrote {}", path.display());
    Ok(())
}

/// `--pprof` / `--flamegraph` (with `--pprof-base` / `--pprof-split`): write the files and
/// print how to open them.
#[allow(clippy::too_many_arguments)]
fn write_exports(
    args: &ProfileArgs,
    ctx: &Context,
    sessions: &[Session],
    profile: &Profile,
    comment: &str,
    found: Option<&Findings>,
    cpt: f64,
    scfg: &steering::SteeringConfig,
) -> anyhow::Result<()> {
    let repo = ctx.root.file_name().map(|n| n.to_string_lossy().into_owned());
    let inp = pprof::Inputs { model: ctx.model, skills: ctx.skills, ledger: ctx.ledger, cpt, repo: repo.as_deref() };
    let extra = parse_labels(&args.labels)?;
    let gs = groups(ctx, sessions, profile, &extra);
    let main = pprof::bytes_groups(&gs, &inp, comment)?;
    let fopts = flame_opts(args);
    if let Some(out) = &args.pprof {
        std::fs::write(out, &main)?;
        let o = out.display();
        eprintln!("wrote {o}; from the repo root:");
        eprintln!("  go tool pprof -http=: {o}");
        if gs.iter().any(|g| !g.attrib.dispatch_calls.is_empty()) {
            // The behavior view: dispatches per line, coloured by model; with --label, two arms
            // side by side.
            match extra.keys().next() {
                Some(k) => eprintln!("  go tool pprof -http=: -sample_index=dispatches -tagroot={k} {o} OTHER.pb.gz"),
                None => eprintln!("  go tool pprof -http=: -sample_index=dispatches {o}"),
            }
        }
        let none = Findings::default();
        eprintln!("  {}", findings::pprof_hint(found.unwrap_or(&none), out));
    }
    if let Some(fg) = &args.flamegraph {
        let new = flame::decode(&main)?;
        let base = match &args.flamegraph_base {
            Some(p) => Some(
                flame::decode(&std::fs::read(p).map_err(|e| anyhow::anyhow!("--flamegraph-base {}: {e}", p.display()))?)
                    .map_err(|e| anyhow::anyhow!("--flamegraph-base {}: {e}", p.display()))?,
            ),
            None => None,
        };
        write_flame(fg, base.as_ref(), &new, &fopts)?;
    }

    if let Some(rev) = &args.pprof_base {
        let (tree, base_model) = crate::lint::diff::build_base(ctx.root, rev, scfg)?;
        let base_skills = steering::discover::skills(&tree.root).unwrap_or_default();
        let base_ctx = Context { root: &tree.root, model: &base_model, skills: &base_skills, ledger: &[] };
        let base_profile = measure::measure(&base_ctx, &[], Gathered::default());
        let comment = format!("aptitude static profile at {rev} ({}); tokens are estimates", &tree.sha[..tree.sha.len().min(12)]);
        let mut bb = pprof::build(&base_profile, &base_model, &base_skills, cpt, repo.as_deref());
        let base_bytes = pprof::finish(&mut bb, &comment)?;
        let head_ctx = Context { root: ctx.root, model: ctx.model, skills: ctx.skills, ledger: &[] };
        let head_profile = measure::measure(&head_ctx, &[], Gathered::default());
        let head_bytes = pprof::bytes(&head_profile, ctx.model, ctx.skills, cpt, repo.as_deref())?;
        if let Some(out) = &args.pprof {
            let base_path = pprof::sibling(out, "base");
            let head_path = pprof::sibling(out, "static");
            std::fs::write(&base_path, &base_bytes)?;
            std::fs::write(&head_path, &head_bytes)?;
            let (b, h) = (base_path.display(), head_path.display());
            eprintln!("wrote {b} (static, {rev}) and {h} (static, working tree):");
            eprintln!("  go tool pprof -http=: -diff_base {b} {h}");
            eprintln!("  go tool pprof -top -diff_base {b} {h}");
        }
        if let Some(fg) = &args.flamegraph {
            let opts = flame::Opts { names: Some((rev.clone(), "working tree".into())), ..fopts.clone() };
            write_flame(&flame::sibling(fg, "static"), Some(&flame::decode(&base_bytes)?), &flame::decode(&head_bytes)?, &opts)?;
        }
    }

    if let Some(key) = &args.pprof_split {
        let parts = pprof::split(gs, &inp, key)?;
        if let Some(out) = &args.pprof {
            let mut written = Vec::new();
            for (v, bytes) in &parts {
                let path = pprof::sibling(out, &format!("{key}-{}", pprof::file_safe(v)));
                std::fs::write(&path, bytes)?;
                written.push((v.clone(), path));
            }
            let paths: Vec<String> = written.iter().map(|(_, p)| p.display().to_string()).collect();
            eprintln!("wrote {} file(s), one per {key}: {}", paths.len(), paths.join(", "));
            for (base, new) in split_diffs(key, &written) {
                eprintln!("  go tool pprof -http=: -diff_base {} {}", base.display(), new.display());
            }
            for p in &paths {
                eprintln!("  go tool pprof -top -sample_index=actions {p}");
            }
        }
        if let Some(fg) = &args.flamegraph {
            let decoded: Vec<(String, flame::Pprof)> =
                parts.iter().map(|(v, b)| Ok((v.clone(), flame::decode(b)?))).collect::<anyhow::Result<_>>()?;
            for (v, p) in &decoded {
                write_flame(&flame::sibling(fg, &format!("{key}-{}", pprof::file_safe(v))), None, p, &fopts)?;
            }
            for ((bv, b), (nv, n)) in flame_split_diffs(key, &decoded) {
                let opts = flame::Opts { names: Some((bv.clone(), nv.clone())), ..fopts.clone() };
                let suffix = format!("{key}-{}-vs-{}", pprof::file_safe(&bv), pprof::file_safe(&nv));
                write_flame(&flame::sibling(fg, &suffix), Some(b), n, &opts)?;
            }
        }
    }
    Ok(())
}

/// One side of a split diff: the label value and its profile.
type Side<'a, T> = (String, &'a T);

/// The `--pprof-split` diffs worth drawing: for `arm`, those of [`split_diffs`]; for other
/// labels only when there are exactly two values (two tests, or four, are not a before/after).
fn flame_split_diffs<'a, T>(key: &str, parts: &'a [(String, T)]) -> Vec<(Side<'a, T>, Side<'a, T>)> {
    let refs: Vec<(String, (String, &T))> = parts.iter().map(|(v, p)| (v.clone(), (v.clone(), p))).collect();
    if key != "arm" && parts.len() != 2 {
        return vec![];
    }
    split_diffs(key, &refs)
}

/// `(base, new)` pairs worth diffing among the `--pprof-split` files: for `arm`, what the
/// steering adds (`without_context` → `as_is`) and what the removed item adds (`variant` →
/// `as_is`), never `trigger` (other tests); for other labels, the first two values.
fn split_diffs<T: Clone>(key: &str, written: &[(String, T)]) -> Vec<(T, T)> {
    let get = |v: &str| written.iter().find(|(x, _)| x == v).map(|(_, p)| p.clone());
    if key != "arm" {
        return match written {
            [a, b, ..] => vec![(a.1.clone(), b.1.clone())],
            _ => vec![],
        };
    }
    let Some(as_is) = get("as_is") else { return vec![] };
    ["without_context", "variant"].iter().filter_map(|base| get(base).map(|b| (b, as_is.clone()))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_parse_and_refuse_reserved_keys() {
        let p = |v: &[&str]| parse_labels(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let ok = p(&["variant=A: dev", "run-id=7"]).unwrap();
        assert_eq!(ok.get("variant").map(String::as_str), Some("A: dev"));
        assert_eq!(ok.get("run-id").map(String::as_str), Some("7"));
        for bad in ["arm=A", "model=x", "variant", "=x", "v=", "a b=c"] {
            assert!(p(&[bad]).is_err(), "{bad}");
        }
        assert!(p(&["v=1", "v=2"]).is_err(), "twice");
        assert!(p(&["arm=x"]).unwrap_err().to_string().contains("variant=x"), "suggests another key");
    }

    #[test]
    fn split_diffs_pair_arms_with_as_is_never_trigger() {
        let w = |vs: &[&str]| -> Vec<(String, PathBuf)> {
            vs.iter().map(|v| (v.to_string(), PathBuf::from(format!("p.arm-{v}.pb.gz")))).collect()
        };
        let pairs = |key: &str, vs: &[&str]| -> Vec<(String, String)> {
            split_diffs(key, &w(vs)).into_iter().map(|(a, b)| (a.display().to_string(), b.display().to_string())).collect()
        };
        let p = |a: &str, b: &str| (format!("p.arm-{a}.pb.gz"), format!("p.arm-{b}.pb.gz"));
        assert_eq!(
            pairs("arm", &["as_is", "trigger", "variant", "without_context"]),
            [p("without_context", "as_is"), p("variant", "as_is")]
        );
        assert_eq!(pairs("arm", &["as_is", "trigger"]), []);
        assert_eq!(pairs("arm", &["trigger", "without_context"]), []);
        assert_eq!(pairs("model", &["a", "b", "c"]), [p("a", "b")]);

        let vals = |key: &str, vs: &[&str]| -> Vec<(String, String)> {
            let parts: Vec<(String, ())> = vs.iter().map(|v| (v.to_string(), ())).collect();
            flame_split_diffs(key, &parts).into_iter().map(|((a, _), (b, _))| (a, b)).collect()
        };
        let q = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(vals("arm", &["as_is", "without_context"]), [q("without_context", "as_is")]);
        assert_eq!(vals("model", &["haiku", "opus"]), [q("haiku", "opus")]);
        assert_eq!(vals("test", &["a", "b", "c"]), [], "three tests are no before/after");
    }
}
