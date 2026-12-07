//! Text rendering of a [`Profile`]: the static view, with measured columns when sessions
//! were read.

use std::collections::BTreeMap;

use std::path::Path;

use super::attrib::{Attribution, DispatchAt, DispatchCall, DispatchTally, ModelSpend, OffLine};
use crate::fmt::{thousands, truncate_chars};
use crate::steering::SkillDir;
use super::measure::{is_build_artifact, kind_str, load_str, Profile, SkillRow, SourceRow};
use crate::steering::SteeringModel;

/// A column-aligned table: the first column left-aligned, the rest right-aligned, except
/// the columns listed in `left` (left-aligned) and trailing free-text columns from `free`
/// on (not padded). Each line is prefixed with `indent`.
fn table(rows: &[Vec<String>], left: &[usize], free: usize, indent: &str) -> String {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut w = vec![0usize; n];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    for r in rows {
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i >= free {
                    c.clone()
                } else if i == 0 || left.contains(&i) {
                    format!("{c:<0$}", w[i])
                } else {
                    format!("{c:>0$}", w[i])
                }
            })
            .collect();
        out.push_str(indent);
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn counts(m: &BTreeMap<String, usize>) -> String {
    let mut v: Vec<(&String, &usize)> = m.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    v.iter().map(|(k, n)| format!("{k} ({n})")).collect::<Vec<_>>().join(", ")
}

/// Which text `tokens` charged the sessions for: the version each had when a steering
/// file's text entered its context, the working tree's only when that version's text is
/// unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ChargedText {
    /// Times a repo steering file's text entered a session's context (loads, skill
    /// invocations, reads).
    pub entries: u64,
    /// Of those, a version other than the working tree's: charged for its own lines.
    pub other_version: u64,
    /// Of those, a version of unknown text (no logged copy, no commit with its hash):
    /// charged on the working tree's text.
    pub on_current: u64,
    /// Sessions with at least one of those.
    pub on_current_sessions: usize,
    /// The files of those.
    pub on_current_files: Vec<String>,
}

impl ChargedText {
    /// The counts of `a`.
    pub fn of(a: &Attribution) -> Self {
        use crate::attribute::store::Held;
        let mut c = ChargedText::default();
        for t in a.held.values() {
            for (h, n) in &t.versions {
                c.entries += n;
                match h {
                    Held::Current => {}
                    Held::Unknown => c.on_current += n,
                    Held::Mapped { .. } => c.other_version += n,
                }
            }
        }
        c.on_current_sessions = a.on_current.iter().map(|(s, _)| s).collect::<std::collections::BTreeSet<_>>().len();
        let files: std::collections::BTreeSet<&String> = a.on_current.iter().map(|(_, f)| f).collect();
        c.on_current_files = files.into_iter().cloned().collect();
        c
    }

    /// `412 entries, each charged as the version the session had: 37 another version than
    /// the working tree's, 2 of unknown text charged as the working tree's (1 session: x.md)`.
    pub fn summary(&self) -> String {
        let mut o = format!(
            "{} entries, each charged as the version the session had: {} another version than the working tree's, {} of unknown text charged as the working tree's",
            self.entries, self.other_version, self.on_current
        );
        if self.on_current > 0 {
            o.push_str(&format!(
                " ({} {}: {})",
                self.on_current_sessions,
                if self.on_current_sessions == 1 { "session" } else { "sessions" },
                self.on_current_files.join(", ")
            ));
        }
        o
    }
}

/// How many of the considered tool calls were traced to one steering line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct HotLines {
    /// Tool calls considered (Bash and the path tools).
    pub considered: u64,
    /// Of those, traced to a unique best-matching line.
    pub traced: u64,
    /// Not traced: two or more lines tied.
    pub ties: u64,
    /// Not traced: no line matched.
    pub no_match: u64,
}

impl HotLines {
    /// The counts of `a`.
    pub fn of(a: &Attribution) -> Self {
        let unattributed = a.unattributed.min(a.considered);
        let ties = a.ties.min(unattributed);
        HotLines { considered: a.considered, traced: a.considered - unattributed, ties, no_match: unattributed - ties }
    }

    /// `62 of 112 tool calls traced to a steering line (15 ties, 35 no match)`.
    pub fn summary(&self) -> String {
        format!(
            "{} of {} tool calls traced to a steering line ({} ties, {} no match)",
            self.traced, self.considered, self.ties, self.no_match
        )
    }
}

fn header(p: &Profile) -> String {
    let mut o = format!("profile of {}", p.root.display());
    if p.sessions.total == 0 {
        o.push_str(": static view (no session logs found; --sessions <glob> reads others)\n");
    } else {
        o.push_str(&format!(
            ": {} sessions ({} yours, {} aptitude runs{}{})\n",
            p.sessions.total,
            p.sessions.user,
            p.sessions.runs,
            p.gathered.runs_from.as_deref().map(|r| format!(" via {r}")).unwrap_or_default(),
            if p.sessions.installed > 0 { format!(", {} in other projects", p.sessions.installed) } else { String::new() }
        ));
        o.push_str("Measured columns are counts from session logs.\n");
    }
    if let Some(i) = &p.gathered.installed {
        o.push_str(&installed_line(i));
    }
    o.push_str("Tokens are estimates (chars / steering.chars_per_token).\n");
    o
}

/// The `--installed` header line(s): aggregate counts, project names only when collected.
pub fn installed_line(i: &super::collect::Installed) -> String {
    let plural = |n: usize, w: &str| if n == 1 { format!("{n} {w}") } else { format!("{n} {w}s") };
    let mut o = format!(
        "installed: {} in {} other {} invoked this repo's skills ({}); {} scanned, logs go back {} days\n",
        plural(i.sessions, "session"),
        i.projects,
        if i.projects == 1 { "project" } else { "projects" },
        plural(i.invocations, "invocation"),
        plural(i.scanned, "session log"),
        i.days_of_logs,
    );
    for m in &i.via_cache {
        let at = if m.commit == "worktree" { "the working tree".to_string() } else { format!("repo@{}", m.commit) };
        o.push_str(&format!("  {}: {} via plugin cache (matches {at})\n", m.skill, plural(m.invocations, "invocation")));
    }
    if i.cache_unmatched > 0 {
        o.push_str(&format!(
            "  {} plugin-cache {} named a repo skill but matched no version of its SKILL.md (not counted)\n",
            i.cache_unmatched,
            if i.cache_unmatched == 1 { "copy" } else { "copies" }
        ));
    }
    if i.sessions > 0 && i.project_names.is_empty() {
        o.push_str("  (--show-projects names them)\n");
    }
    for n in &i.project_names {
        o.push_str(&format!("  {n}\n"));
    }
    o
}

fn totals_line(p: &Profile) -> String {
    let t = &p.totals;
    format!(
        "always loaded: {} tokens ({} from always-loaded files, {} from skill listings)\n",
        t.always_loaded, t.from_files, t.from_listings
    )
}

fn source_cells(r: &SourceRow, measured: bool) -> Vec<String> {
    let mut v = vec![
        r.source.clone(),
        r.kind.clone().unwrap_or_else(|| "-".into()),
        r.load.clone().unwrap_or_else(|| format!("({})", r.mem_type.as_deref().unwrap_or("outside repo"))),
        r.tokens.to_string(),
    ];
    if measured {
        match &r.measured {
            Some(m) => v.extend([
                m.sessions_loaded.to_string(),
                m.sessions_startup.to_string(),
                m.loads.to_string(),
                m.disagreement.as_ref().map(|d| format!("! {d}")).unwrap_or_default(),
            ]),
            None => v.extend([String::new(), String::new(), String::new(), String::new()]),
        }
    }
    v
}

fn skill_cells(r: &SkillRow, measured: bool) -> Vec<String> {
    let opt = |t: Option<u32>| t.map_or("-".into(), |t| t.to_string());
    let mut v = vec![
        format!("{}{}", r.skill, if r.in_repo { "" } else { " (not in repo)" }),
        opt(r.listing_tokens),
        opt(r.body_tokens),
        if r.in_repo { format!("{} ({})", r.md_files, r.md_tokens) } else { "-".into() },
        if r.in_repo { r.other_files.to_string() } else { "-".into() },
    ];
    if measured {
        let m = r.measured.clone().unwrap_or_default();
        let mut then = counts(&m.then_invoked);
        if !m.trigger_competitors.is_empty() {
            if !then.is_empty() {
                then.push_str("; ");
            }
            then.push_str(&format!("trigger runs also fired: {}", counts(&m.trigger_competitors)));
        }
        v.extend([
            m.listed_sessions.to_string(),
            m.invoked_sessions.to_string(),
            m.invocations.to_string(),
            if m.invoked_sessions == 0 { "-".into() } else { format!("{}/{}", m.invoked_first, m.invoked_sessions) },
            opt(m.injected_tokens),
            opt(m.transitive_tokens),
            then,
        ]);
    }
    v
}

/// Unopened files named in full up to this many; beyond it, only counted.
const NAME_UNOPENED: usize = 5;

/// The default text report: the header, the findings (top [`super::findings::TOP`] of each
/// list) when sessions were read, then the tables.
pub fn text(p: &Profile, findings: Option<&super::findings::Findings>) -> String {
    text_charged(p, findings, None)
}

/// [`text`], with the header saying which text the tokens charged ([`ChargedText`]).
pub fn text_charged(p: &Profile, findings: Option<&super::findings::Findings>, charged: Option<&ChargedText>) -> String {
    let measured = p.sessions.total > 0;
    let mut o = header(p);
    if let Some(c) = charged.filter(|_| measured) {
        o.push_str(&format!("Steering text entering context: {}.\n", c.summary()));
    }
    if let Some(f) = findings.filter(|_| measured) {
        o.push('\n');
        o.push_str(&super::findings::text(f, p, Some(super::findings::TOP)));
    }

    o.push_str(&format!("\nsteering files ({})\n", p.sources.len()));
    if p.sources.is_empty() {
        o.push_str("  none\n");
    } else {
        let mut head = vec!["path", "kind", "load", "tokens"];
        if measured {
            head.extend(["loaded in", "at startup", "loads", "note"]);
        }
        let mut rows = vec![head.into_iter().map(String::from).collect::<Vec<_>>()];
        rows.extend(p.sources.iter().map(|r| source_cells(r, measured)));
        o.push_str(&table(&rows, &[1, 2], if measured { 7 } else { 4 }, "  "));
    }

    o.push_str(&format!("\nskills ({})\n", p.skills.len()));
    if p.skills.is_empty() {
        o.push_str("  none\n");
    } else {
        let mut head = vec!["skill", "listing", "body", "md files (tokens)", "other files"];
        if measured {
            head.extend(["listed", "invoked", "calls", "first", "injected", "+transitive", "then invoked"]);
        }
        let mut rows = vec![head.into_iter().map(String::from).collect::<Vec<_>>()];
        rows.extend(p.skills.iter().map(|r| skill_cells(r, measured)));
        o.push_str(&table(&rows, &[], if measured { 11 } else { 5 }, "  "));
        if p.other_listed > 0 {
            o.push_str(&format!("  + {} other skills listed (not in the repo), never invoked\n", p.other_listed));
        }
    }

    if measured {
        o.push_str("\nskill files (opened in the turn after an invocation: Read, Grep, Bash reads, Bash exec)\n");
        if p.skill_files.is_empty() {
            o.push_str("  no repo skill was invoked\n");
        }
        for sf in &p.skill_files {
            o.push_str(&format!("  {} ({} invocations)\n", sf.skill, sf.invocations));
            let opened: Vec<_> = sf.files.iter().filter(|f| f.opened > 0).collect();
            let unopened: Vec<&str> = sf.files.iter().filter(|f| f.opened == 0).map(|f| f.path.as_str()).collect();
            if !opened.is_empty() {
                let mut rows = vec![["file", "opened", "first", "via"].map(String::from).to_vec()];
                for f in opened {
                    rows.push(vec![
                        f.path.clone(),
                        format!("{}/{}", f.opened, sf.invocations),
                        f.first_opened.to_string(),
                        counts(&f.via),
                    ]);
                }
                o.push_str(&table(&rows, &[], 3, "    "));
            }
            match unopened.len() {
                0 => {}
                n if n <= NAME_UNOPENED => {
                    o.push_str(&format!("    not opened in any of {} invocations: {}\n", sf.invocations, unopened.join(", ")))
                }
                n => o.push_str(&format!(
                    "    {n} files not opened in any of {} invocations (--files lists them)\n",
                    sf.invocations
                )),
            }
        }
    }

    o.push('\n');
    o.push_str(&totals_line(p));
    o
}

/// `--files`: one line per steering file (`path kind load tokens items`, plus `used` when
/// sessions were read), then the always-loaded total.
pub fn files(p: &Profile, model: &SteeringModel) -> String {
    let measured = p.sessions.total > 0;
    let mut head = vec!["path", "kind", "load", "tokens", "items"];
    if measured {
        head.push("used");
    }
    let mut rows = vec![head.into_iter().map(String::from).collect::<Vec<_>>()];
    for s in model.sources.iter().filter(|s| !is_build_artifact(&s.path)) {
        let path = s.path.to_string_lossy().into_owned();
        let items = model.items.iter().filter(|i| i.source == s.path).count();
        let mut row =
            vec![path.clone(), kind_str(s.kind).to_string(), load_str(&s.load), s.tokens.to_string(), items.to_string()];
        if measured {
            row.push(used(p, s.skill.as_deref(), &path, s.kind == crate::steering::SourceKind::Skill));
        }
        rows.push(row);
    }
    if measured {
        for r in p.sources.iter().filter(|r| r.kind.is_none()) {
            let mut row = source_cells(r, false);
            row.push(String::new());
            row.push(used(p, None, &r.source, false));
            rows.push(row);
        }
    }
    let mut out = table(&rows, &[1, 2], 5, "");
    out.push('\n');
    out.push_str(&totals_line(p));
    out
}

/// The `used` cell of `--files`.
fn used(p: &Profile, skill: Option<&str>, path: &str, is_skill_md: bool) -> String {
    let total = p.sessions.total - p.sessions.installed;
    if let Some(r) = p.sources.iter().find(|r| r.source == path) {
        return r.measured.as_ref().map_or(String::new(), |m| format!("loaded in {}/{total} sessions", m.sessions_loaded));
    }
    let Some(skill) = skill else { return String::new() };
    let invocations = p
        .skills
        .iter()
        .find(|r| r.skill == skill)
        .and_then(|r| r.measured.as_ref())
        .map_or(0, |m| m.invocations);
    if is_skill_md {
        return format!("invoked {invocations} times");
    }
    if invocations == 0 {
        return "-".into();
    }
    let opened = p
        .skill_files
        .iter()
        .find(|f| f.skill == skill)
        .and_then(|f| f.files.iter().find(|r| r.path == path))
        .map_or(0, |r| r.opened);
    format!("opened in {opened}/{invocations} invocations")
}

/// One spot that subagent dispatches landed on, for one actual model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DispatchRow {
    /// Repo-relative path of the file.
    pub path: String,
    /// The skill that owns it.
    pub skill: Option<String>,
    /// Where in the file.
    pub at: DispatchAt,
    /// The current text of the line (trimmed), for a line.
    pub text: Option<String>,
    /// By requested model ([`super::attrib::INHERIT`] when unset).
    pub requested: BTreeMap<String, u64>,
    /// The model the subagents ran on.
    pub actual: String,
    /// Sessions with at least one.
    pub sessions: usize,
    /// What they spent.
    pub spend: ModelSpend,
}

/// The `dispatches` section: main-session subagent dispatches by the line that set them up.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Dispatches {
    /// Per (spot, actual model), by spot.
    pub rows: Vec<DispatchRow>,
    /// Dispatches that landed nowhere.
    pub unattributed: DispatchTally,
    /// Of those, the ones where lines tied.
    pub ties: u64,
    /// Every dispatch.
    pub calls: Vec<DispatchCall>,
}

impl Dispatches {
    /// The section of `a` (`None` without dispatches); `root`: the repo, for line texts.
    pub fn of(a: &Attribution, root: &Path, skills: &[SkillDir]) -> Option<Self> {
        if a.dispatch_calls.is_empty() {
            return None;
        }
        let mut rows = Vec::new();
        for ((path, at), t) in &a.dispatches {
            let skill = skills.iter().find(|s| Path::new(path).starts_with(&s.dir)).map(|s| s.name.clone());
            let text = match at {
                DispatchAt::Line(l) => std::fs::read_to_string(root.join(path))
                    .ok()
                    .and_then(|f| f.lines().nth((*l as usize).saturating_sub(1)).map(|l| l.trim().to_string())),
                _ => None,
            };
            for (actual, spend) in &t.actual {
                let here: Vec<&DispatchCall> = a
                    .dispatch_calls
                    .iter()
                    .filter(|c| c.at.as_ref().is_some_and(|(p, x)| p == path && x == at) && &c.actual == actual)
                    .collect();
                let mut requested: BTreeMap<String, u64> = BTreeMap::new();
                for c in &here {
                    *requested.entry(c.requested.clone()).or_default() += 1;
                }
                let sessions = here.iter().map(|c| &c.session).collect::<std::collections::BTreeSet<_>>().len();
                rows.push(DispatchRow {
                    path: path.clone(),
                    skill: skill.clone(),
                    at: *at,
                    text: text.clone(),
                    requested,
                    actual: actual.clone(),
                    sessions,
                    spend: spend.clone(),
                });
            }
        }
        Some(Dispatches { rows, unattributed: a.dispatches_unattributed.clone(), ties: a.dispatch_ties, calls: a.dispatch_calls.clone() })
    }

    /// The text section.
    pub fn text(&self) -> String {
        let mut o = format!(
            "\nsubagent dispatches ({}: the main session's Agent/Task calls, on the skill line that set each up; tokens: what its subagent spent, raw)\n",
            self.calls.len()
        );
        let list = |m: &BTreeMap<String, u64>| m.iter().map(|(k, n)| format!("{k} ({n})")).collect::<Vec<_>>().join(", ");
        let mut rows = vec![["skill", "where", "dispatches", "requested", "ran on", "subagent tokens", "line"].map(String::from).to_vec()];
        for r in &self.rows {
            let file = match &r.skill {
                Some(_) => Path::new(&r.path).file_name().map_or(r.path.clone(), |f| f.to_string_lossy().into_owned()),
                None => r.path.clone(),
            };
            let at = match r.at {
                DispatchAt::Line(l) => format!("{file}:{l}"),
                DispatchAt::File => format!("{file} (no line)"),
                DispatchAt::Off(OffLine::Removed(Some(h))) => format!("{file}: removed line under :{h}"),
                DispatchAt::Off(OffLine::Removed(None)) => format!("{file}: removed line"),
                DispatchAt::Off(OffLine::Older) => format!("{file}: older version"),
            };
            rows.push(vec![
                r.skill.clone().unwrap_or_else(|| "-".into()),
                at,
                r.spend.dispatches.to_string(),
                list(&r.requested),
                r.actual.clone(),
                thousands(r.spend.tokens),
                r.text.as_deref().map(|t| truncate_chars(t, 50)).unwrap_or_default(),
            ]);
        }
        if self.rows.is_empty() {
            o.push_str("  none landed on a skill file\n");
        } else {
            o.push_str(&table(&rows, &[1, 3, 4], 6, "  "));
        }
        let u = &self.unattributed;
        if u.calls > 0 {
            let actual = u
                .actual
                .iter()
                .map(|(k, s)| format!("{k} ({}, {} tokens)", s.dispatches, thousands(s.tokens)))
                .collect::<Vec<_>>()
                .join(", ");
            o.push_str(&format!("  unattributed: {} ({} ties); requested {}; ran on {actual}\n", u.calls, self.ties, list(&u.requested)));
        }
        o
    }
}
