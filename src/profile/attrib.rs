//! Session activity tallied onto steering lines: what gives `profile --pprof` measured depth
//! below the file frame, and `profile`'s findings their rows. Which line each call, read and
//! open belongs to is [`crate::attribute`]'s answer; this module counts.
//!
//! - hot lines: each tool call on the steering line that names it, with its outcome;
//! - reads: `Read` (with `offset`/`limit`), Bash `cat` / `head` / `sed -n 'A,Bp'` of a
//!   steering file (the same, residency included), and `Grep` content hits, per line read;
//! - residency: how many API calls each loaded file sat through after it entered context;
//! - held: the version of a file the session had each time its text entered context (load,
//!   invocation, read), what pprof's `tokens` charge ([`crate::attribute::store::Held`]);
//! - edges: which reference line led to a skill file being opened
//!   ([`crate::attribute::Attributor::edge`]);
//! - dispatches: each main-log `Agent`/`Task` call on the skill line that set it up
//!   ([`crate::attribute::Attributor::dispatch`]), else on the one skill file the main agent
//!   read in that turn (a file-level `(dispatch)` spot), with the models it asked for and ran
//!   on and the tokens its subagent spent ([`crate::trace::Trace::dispatch_spend`]);
//! - calls: per line, the failed calls (denied, errored) and the permission prompts the
//!   user answered with an approval (`decided_by` `user_*`), with the sessions, commands and
//!   reasons behind them: what `profile`'s findings list. One call is one entry, on its
//!   primary line (its first part's), naming its other parts' lines as `also` and the
//!   `needs-approval` finding that predicted it.
//!
//! pprof's `actions` count a call on each part's line. A line of a version the session saw
//! that changed or was deleted since lands under its nearest surviving enclosing heading as
//! removed (`off_lines`, [`Spot::Removed`]), never on a current line; with no text for the
//! version, under the file as an older version ([`Spot::Older`]). Ambiguous calls are
//! counted in `unattributed` (and `ties`), never guessed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::Value;

use super::measure::{is_build_artifact, is_markdown, Context, PathMap};
use super::session::{Call, Dispatch, Session};
use crate::attribute::paths::{bash_reads, line_range};
use crate::attribute::shown;
use crate::attribute::store::{Held, Place};
use crate::attribute::versions::Via;
use crate::attribute::{Attributor, InContext, Line, Match, TextStore};
use crate::ledger::Usage;
use crate::parser::ToolOutcome;
use crate::steering::shell::AskKind;
use crate::steering::SourceKind;
use crate::trigger::detect::skill_matches;

/// Labels shared by every sample of one session (pprof string labels).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct Labels {
    /// `user` | `run` | `installed`.
    pub origin: String,
    /// Repo-relative test path, for runs.
    pub test: Option<String>,
    /// `as_is` | `without_context` | `variant` | `trigger`, for runs.
    pub arm: Option<String>,
    /// Model, for runs.
    pub model: Option<String>,
    /// Steering hash, for runs.
    pub steering_hash: Option<String>,
    /// `profile --label key=value`: the same on every group (e.g. `variant=A` to tell two
    /// profiles apart once merged).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra: std::collections::BTreeMap<String, String>,
}

impl Labels {
    /// The labels of session `s`.
    pub fn of(s: &Session) -> Labels {
        Labels {
            origin: match s.origin {
                super::session::Origin::User => "user",
                super::session::Origin::Run => "run",
                super::session::Origin::Installed => "installed",
            }
            .to_string(),
            test: s.test_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            arm: s.arm.clone(),
            model: s.model.clone(),
            steering_hash: s.steering_hash.clone(),
            extra: Default::default(),
        }
    }
}

/// What landed on one steering line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct LineHits {
    /// Tool calls attributed to this line (any outcome).
    pub actions: u64,
    /// Of those, denied.
    pub denials: u64,
    /// Of those, errored.
    pub errors: u64,
    /// Times this line was read (a `Read` covering it, whole-file or ranged; a `Grep` content hit).
    pub reads: u64,
    /// Of the attributed calls, those the user approved at a permission prompt.
    pub prompts: u64,
}

/// Where a hit landed in the working tree's file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Spot {
    /// A current line (1-based): the session's line is unchanged there.
    Line(u32),
    /// A line of the session's version that changed or was deleted since.
    Removed {
        /// `(current line, text)` of its nearest enclosing heading that survives.
        heading: Option<(u32, String)>,
        /// The old line, trimmed.
        text: String,
    },
    /// A version of the file whose text is unknown.
    Older,
}

/// Where a hit off the current lines landed, for pprof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub enum OffLine {
    /// A removed line, under the current line of its nearest surviving enclosing heading.
    Removed(Option<u32>),
    /// A version of the file whose text is unknown.
    Older,
}

/// Failed calls or answered permission prompts that landed on one [`Spot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CallTally {
    /// Calls.
    pub calls: u64,
    /// Of those, from a session that saw another version of the file (mapped by a diff).
    pub from_older: u64,
    /// Of those, mapped from a version inferred from git by time (`via: git-time`).
    pub via_git_time: u64,
    /// Of those, denied.
    pub denied: u64,
    /// Of those, errored.
    pub errored: u64,
    /// Sessions (log paths) with at least one.
    pub sessions: BTreeSet<PathBuf>,
    /// By decision (`user_once`, `config`, ...).
    pub decided_by: BTreeMap<String, u64>,
    /// By command (Bash) or target path, as called.
    pub targets: BTreeMap<String, u64>,
    /// By reason (first line of the result text of a failed call).
    pub reasons: BTreeMap<String, u64>,
    /// The lines of the calls' other parts (a compound command), counted here only: `:77`,
    /// `other.md:12`, `a line removed since`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub also: BTreeMap<String, u64>,
    /// The `needs-approval` finding that predicted the calls, when the call exhibits its
    /// construct: `lint: needs-approval` (on this line), `variable set at :53 (lint:
    /// needs-approval)`, `variable set at old line 76, removed since`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lint: BTreeMap<String, u64>,
}

/// `text` with the session's cwd written as `.` (and `./` dropped), in both macOS forms
/// (`/private/var/...` and `/var/...`): run workspaces are temp dirs.
fn relative_to_cwd(text: &str, cwd: Option<&str>) -> String {
    let Some(cwd) = cwd.map(|c| c.trim_end_matches('/')).filter(|c| c.len() > 1) else { return text.to_string() };
    let mut out = text.to_string();
    let mut forms = vec![cwd.to_string()];
    if let Some(short) = cwd.strip_prefix("/private") {
        forms.push(short.to_string());
    }
    for f in forms {
        out = out.replace(&format!("{f}/"), "").replace(&f, ".");
    }
    out
}

impl CallTally {
    fn add(&mut self, s: &Session, c: &Call, via: Option<Via>) {
        self.calls += 1;
        self.from_older += u64::from(via.is_some());
        self.via_git_time += u64::from(via == Some(Via::GitTime));
        match c.outcome {
            Some(ToolOutcome::Denied) => self.denied += 1,
            Some(ToolOutcome::Error) => self.errored += 1,
            _ => {}
        }
        self.sessions.insert(s.path.clone());
        if let Some(d) = c.decided_by {
            *self.decided_by.entry(d.as_str().to_string()).or_default() += 1;
        }
        let target = c.input.get("command").or_else(|| c.input.get("file_path")).or_else(|| c.input.get("path"));
        if let Some(t) = target.and_then(Value::as_str) {
            *self.targets.entry(relative_to_cwd(t, s.cwd.as_deref())).or_default() += 1;
        }
        if let Some(r) = &c.reason {
            *self.reasons.entry(r.clone()).or_default() += 1;
        }
    }
}

/// Where a subagent dispatch landed in a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchAt {
    /// A current line (1-based).
    Line(u32),
    /// A line of another version, off the current lines.
    Off(OffLine),
    /// No line matched; the file is the one skill file the main agent read in that turn.
    File,
}

/// The requested model of a dispatch that set none.
pub const INHERIT: &str = "(inherit)";
/// The actual model of a dispatch with no subagent log tied to it.
pub const NO_LOG: &str = "(no subagent log)";

/// What dispatches that ran on one model spent.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ModelSpend {
    /// Dispatches.
    pub dispatches: u64,
    /// Raw tokens (every kind summed).
    pub tokens: u64,
    /// By kind.
    pub usage: Usage,
    /// API calls.
    pub api_calls: u64,
}

impl ModelSpend {
    fn add(&mut self, u: &Usage, api_calls: u64) {
        self.dispatches += 1;
        self.tokens += u.total();
        self.usage.input += u.input;
        self.usage.cache_read += u.cache_read;
        self.usage.cache_write_5m += u.cache_write_5m;
        self.usage.cache_write_1h += u.cache_write_1h;
        self.usage.output += u.output;
        self.api_calls += api_calls;
    }
}

/// Subagent dispatches that landed on one spot (or on none).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DispatchTally {
    /// Dispatches.
    pub calls: u64,
    /// Sessions (log paths) with at least one.
    pub sessions: BTreeSet<PathBuf>,
    /// By requested model (the call's `model`; [`INHERIT`] when unset).
    pub requested: BTreeMap<String, u64>,
    /// By the model the subagent ran on ([`NO_LOG`] without a subagent log).
    pub actual: BTreeMap<String, ModelSpend>,
    /// `(requested model, actual model, subagent_type)` → (dispatches, raw tokens): the
    /// pprof samples.
    #[serde(skip)]
    pub samples: BTreeMap<(String, String, String), (u64, u64)>,
}

impl DispatchTally {
    fn add(&mut self, s: &Session, d: &Dispatch) {
        self.calls += 1;
        self.sessions.insert(s.path.clone());
        let requested = d.model.clone().unwrap_or_else(|| INHERIT.into());
        *self.requested.entry(requested.clone()).or_default() += 1;
        let actual = d.actual();
        let (u, n) = d.spend.as_ref().map_or((Usage::default(), 0), |sp| (sp.usage, sp.api_calls));
        self.actual.entry(actual.clone()).or_default().add(&u, n);
        let e = self.samples.entry((requested, actual, d.subagent_type.clone().unwrap_or_default())).or_default();
        e.0 += 1;
        e.1 += u.total();
    }
}

impl Dispatch {
    /// The model its subagent ran on, or [`NO_LOG`].
    pub fn actual(&self) -> String {
        self.spend.as_ref().and_then(|sp| sp.model.clone()).unwrap_or_else(|| NO_LOG.into())
    }
}

/// One dispatch, where it landed: what `profile --json` lists per call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DispatchCall {
    /// The session's log.
    pub session: PathBuf,
    /// tool_use id.
    pub id: String,
    /// The call's `subagent_type`.
    pub subagent_type: Option<String>,
    /// The call's `description`.
    pub description: Option<String>,
    /// The call's `model`, or [`INHERIT`].
    pub requested: String,
    /// The model its subagent ran on, or [`NO_LOG`].
    pub actual: String,
    /// Raw tokens of its subagent (and the subagents that one started).
    pub tokens: u64,
    /// By kind.
    pub usage: Usage,
    /// API calls.
    pub api_calls: u64,
    /// Subagent logs rolled in.
    pub agents: u32,
    /// `(repo-relative path, spot)`, when it landed.
    pub at: Option<(String, DispatchAt)>,
    /// Lines tied for it (it landed nowhere).
    pub tied: bool,
}

/// One tool call on a current steering line (a hot line): what `profile --annotate` lists
/// per line. A call whose parts land on several lines has one entry per line.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CallHit {
    /// The session's log.
    pub session: PathBuf,
    /// tool_use id.
    pub id: String,
    /// Canonical tool name (`Bash`, `Read`, ...).
    pub tool: String,
    /// What it ran, short: a Bash part's command and subcommand (`npm test`,
    /// [`crate::attribute::command::part_shape`]), a path tool's repo-relative target.
    pub shape: String,
    /// Made by a subagent.
    pub subagent: bool,
    /// Repo-relative steering path.
    pub path: String,
    /// 1-based current line.
    pub line: u32,
}

/// How long a loaded file stayed in context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Residency {
    /// Times it entered context.
    pub loads: u64,
    /// Sum over loads of (file tokens × API calls from the load to the session's end or the
    /// next compaction, inclusive), priced in input-token equivalents: the first call writes
    /// the cache (1.25), each later call reads it (0.1).
    pub weighted: u64,
}

/// How a steering file's text entered a session's context: what `profile --pprof`'s
/// `tokens` multiply by (loads, invocations, opens).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    /// Loaded as memory (CLAUDE.md, rules, ...).
    Load,
    /// A skill's SKILL.md body, injected on invocation.
    Invoke,
    /// Read (`Read`, Bash `cat` / `head` / `sed -n`, a Bash result showing most of a skill file).
    Read,
}

/// The versions of one file the sessions had each time its text entered context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldTally {
    /// Each distinct version held, and how many times.
    pub versions: Vec<(Held, u64)>,
}

impl HeldTally {
    fn add(&mut self, h: Held) {
        match self.versions.iter_mut().find(|(v, _)| *v == h) {
            Some((_, n)) => *n += 1,
            None => self.versions.push((h, 1)),
        }
    }

    /// Times counted.
    pub fn total(&self) -> u64 {
        self.versions.iter().map(|(_, n)| n).sum()
    }
}

/// Everything attributed from a set of sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Attribution {
    /// `(repo-relative steering path, 1-based line, agent)` → hits; agent is `main` or `subagent`.
    pub lines: BTreeMap<(String, u32, String), LineHits>,
    /// Hits from other versions that map to no current line: `(path, where, agent)`.
    pub off_lines: BTreeMap<(String, OffLine, String), LineHits>,
    /// Repo-relative steering path → residency.
    pub residency: BTreeMap<String, Residency>,
    /// `(from path, from line, to path)` → opens of `to` attributed to that reference line.
    pub edges: BTreeMap<(String, u32, String), u64>,
    /// Tool calls that matched no steering line, or tied between lines.
    pub unattributed: u64,
    /// Tool calls considered for a hot line (Bash and the path tools; never Skill or other
    /// tools): attributed + `unattributed`.
    pub considered: u64,
    /// Of `unattributed`, the calls where two or more lines tied for the best match.
    pub ties: u64,
    /// `(repo-relative path, spot)` → failed calls (denied or errored) attributed there.
    pub failures: BTreeMap<(String, Spot), CallTally>,
    /// The same for calls the user approved at a permission prompt.
    pub prompts: BTreeMap<(String, Spot), CallTally>,
    /// Failed calls (denied or errored) in all sessions, attributed or not.
    pub failed_calls: u64,
    /// Calls the user approved at a permission prompt, attributed or not.
    pub prompted_calls: u64,
    /// `(repo-relative path, spot)` → main-log subagent dispatches that landed there.
    pub dispatches: BTreeMap<(String, DispatchAt), DispatchTally>,
    /// Dispatches that landed nowhere (no line matched, or lines tied).
    pub dispatches_unattributed: DispatchTally,
    /// Of those, the dispatches where two or more lines tied.
    pub dispatch_ties: u64,
    /// Every main-log dispatch, in session then log order.
    pub dispatch_calls: Vec<DispatchCall>,
    /// Every tool call that landed on a current line, per line, in session then log order.
    pub call_hits: Vec<CallHit>,
    /// `(repo-relative path, how it entered context)` → the versions the sessions had then:
    /// `tokens` charges a session for the text it had, not the working tree's.
    #[serde(skip)]
    pub held: BTreeMap<(String, Entry), HeldTally>,
    /// `(session, path)` whose text entered context in a version of unknown text (no logged
    /// copy, no commit with its hash): charged on the working tree's text.
    pub on_current: BTreeSet<(PathBuf, String)>,
}


/// The steering of a [`Context`] as attribution sees it, and where logged paths land in it.
struct Profiler<'a> {
    attr: Attributor,
    map: PathMap<'a>,
    ctx: &'a Context<'a>,
    /// The working tree's markdown skill files (doc index) with their
    /// [`shown::file_keys`]: what a Bash result is matched against.
    shown_docs: Vec<(usize, Vec<u64>)>,
}

impl<'a> Profiler<'a> {
    fn new(ctx: &'a Context<'a>) -> Self {
        let store = TextStore::steering(ctx.root, ctx.model, ctx.skills, is_build_artifact);
        let shown_docs = store
            .docs
            .iter()
            .enumerate()
            .filter(|(i, d)| d.base == *i && d.kind == SourceKind::SkillFile && is_markdown(&d.key))
            .map(|(i, d)| (i, shown::file_keys(d.idx.lines.iter().map(String::as_str))))
            .filter(|(_, k)| !k.is_empty())
            .collect();
        Profiler { attr: Attributor::new(store, ctx.root), map: PathMap::new(ctx.root, ctx.skills), ctx, shown_docs }
    }

    /// The doc index of a logged path, if it is a steering source.
    fn source_of(&self, abs: &str, s: &Session) -> Option<usize> {
        let (key, _) = self.map.key(abs, s);
        self.attr.store.by_key(&key)
    }

    /// The SKILL.md doc of a Skill call.
    fn skill_md_of(&self, c: &Call, s: &Session) -> Option<usize> {
        let param = c.input.get("skill").and_then(Value::as_str)?.trim_start_matches('/');
        if let Some(d) = self.ctx.skills.iter().find(|d| skill_matches(param, &d.name)) {
            return self.attr.store.by_key(&d.skill_md.to_string_lossy());
        }
        let base = s.base_dirs.get(&c.id)?;
        self.source_of(&format!("{}/SKILL.md", base.trim_end_matches('/')), s)
    }

    /// The hits of line `l` of version `a` for `agent`, where that line lands.
    fn hits<'o>(&self, out: &'o mut Attribution, a: usize, l: u32, agent: &str) -> &'o mut LineHits {
        let key = self.attr.store.docs[a].key.clone();
        match self.attr.store.place(a, l) {
            Place::Line(line, _) => out.lines.entry((key, line, agent.to_string())).or_default(),
            Place::Removed { heading, .. } => {
                out.off_lines.entry((key, OffLine::Removed(heading.map(|h| h.0)), agent.to_string())).or_default()
            }
            Place::Older => out.off_lines.entry((key, OffLine::Older, agent.to_string())).or_default(),
        }
    }

    /// Line `l` of version `a` as named from a row of version `from`'s file: `:77` (same
    /// file), `other.md:77`, `old line 76, removed since`, `an older version of other.md`.
    fn label(&self, a: usize, l: u32, from: usize) -> String {
        let docs = &self.attr.store.docs;
        let same = docs[a].key == docs[from].key;
        let file = if same { String::new() } else { docs[a].key.clone() };
        match self.attr.store.place(a, l) {
            Place::Line(c, _) => format!("{file}:{c}"),
            Place::Removed { .. } if same => format!("old line {l}, removed since"),
            Place::Removed { .. } => format!("{file} old line {l}, removed since"),
            Place::Older => format!("an older version of {}", docs[a].key),
        }
    }

    /// The `needs-approval` finding that predicted Bash call `c` landing on `lines`
    /// ([`Attributor::predicted`], as run evidence names it), named from the primary line's
    /// file: on that line, `lint: needs-approval`; a variable set on another, `variable set
    /// at :53 (lint: needs-approval)` or `variable set at old line 76, removed since`.
    fn lint_note(&self, c: &Call, lines: &[Line]) -> Option<String> {
        let cmd = c.input.get("command").and_then(Value::as_str)?;
        let ((a, at), ask) = self.attr.predicted(cmd, c.reason.as_deref().unwrap_or(""), lines)?;
        let (a0, l0) = lines[0];
        if (a, at) == (a0, l0) {
            return Some("lint: needs-approval".into());
        }
        let place = self.label(a, at, a0);
        let removed = matches!(self.attr.store.place(a, at), Place::Removed { .. } | Place::Older);
        let what = if ask.kind == AskKind::AssignedVariable { "variable set at" } else { "needs-approval at" };
        Some(if removed { format!("{what} {place}") } else { format!("{what} {place} (lint: needs-approval)") })
    }

    /// Version `v`'s text entered the context of session `s` (`how`): charge it.
    fn charge(&self, out: &mut Attribution, s: &Session, v: usize, how: Entry) {
        let key = self.attr.store.docs[v].key.clone();
        let held = self.attr.store.held(v);
        if held == Held::Unknown {
            out.on_current.insert((s.path.clone(), key.clone()));
        }
        out.held.entry((key, how)).or_default().add(held);
    }

    /// A read of `range` of version `i` (absolute path `target`) by `c` that ran: reads on
    /// its lines; for a skill file, the edge that led to it, residency, and context.
    #[allow(clippy::too_many_arguments)]
    fn read(
        &self,
        cx: &mut InContext,
        out: &mut Attribution,
        s: &Session,
        c: &Call,
        i: usize,
        range: std::ops::RangeInclusive<u32>,
        target: &str,
    ) {
        let doc = &self.attr.store.docs[i];
        let agent = if c.subagent { "subagent" } else { "main" };
        for l in range.clone() {
            self.hits(out, i, l, agent).reads += 1;
        }
        if !matches!(doc.kind, SourceKind::Skill | SourceKind::SkillFile) {
            return;
        }
        if !c.subagent {
            cx.last_read = Some(i);
        }
        if let Some((a, cur)) = self.attr.edge(cx, i, &form(&self.map, target, s)) {
            *out.edges.entry((self.attr.store.docs[a].key.clone(), cur, doc.key.clone())).or_insert(0) += 1;
        }
        if !c.subagent {
            let len = doc.idx.lines.len();
            let covered = u64::from(range.end().saturating_sub(*range.start()) + 1).min(len as u64);
            let tokens = if len == 0 { u64::from(doc.tokens) } else { u64::from(doc.tokens) * covered / len as u64 };
            add_residency(out, &doc.key, tokens, calls_resident(s, &c.ts));
        }
        cx.activate(i);
    }
}

/// A logged absolute path in its repo-relative form, as refs name it.
fn form(map: &PathMap, abs: &str, s: &Session) -> String {
    let (key, _) = map.key(abs, s);
    key.strip_prefix("workspace:").unwrap_or(&key).trim_end_matches('/').to_string()
}

/// API calls strictly after `ts`, up to the next compaction after `ts` (or the end).
fn calls_resident(s: &Session, ts: &str) -> u64 {
    let end = s.compactions.iter().find(|c| c.as_str() > ts);
    s.api_calls.iter().filter(|a| a.as_str() > ts && end.is_none_or(|e| a.as_str() < e.as_str())).count() as u64
}

fn add_residency(out: &mut Attribution, key: &str, tokens: u64, calls: u64) {
    let r = out.residency.entry(key.to_string()).or_default();
    r.loads += 1;
    if calls > 0 {
        r.weighted += (tokens * 125 + tokens * 10 * (calls - 1)).div_ceil(100);
    }
}

/// The 1-based line range a Read covers: `offset` is the first line, `limit` the count.
fn read_range(c: &Call, len: usize) -> std::ops::RangeInclusive<u32> {
    line_range(
        c.input.get("offset").and_then(Value::as_u64).unwrap_or(1),
        c.input.get("limit").and_then(Value::as_u64),
        len,
    )
}

fn ran(c: &Call) -> bool {
    !matches!(c.outcome, Some(ToolOutcome::Denied) | Some(ToolOutcome::Error))
}

/// Attribute `sessions` onto the steering of `ctx`.
pub fn attribute(ctx: &Context, sessions: &[Session]) -> Attribution {
    let mut p = Profiler::new(ctx);
    let mut out = Attribution::default();
    for s in sessions {
        attribute_one(&mut p, s, &mut out);
    }
    out
}

fn attribute_one(p: &mut Profiler, s: &Session, out: &mut Attribution) {
    let cwd = s.cwd.as_deref();
    let mut cx = InContext::default();
    let mut loads: Vec<(String, usize, u64)> = Vec::new();
    for l in &s.loads {
        let (key, repo) = p.map.key(&l.path, s);
        if !repo {
            continue; // outside the repo (`~/.claude/CLAUDE.md`, a workspace-only file)
        }
        let idx = p.attr.store.by_key(&key);
        let tokens = idx.map_or(l.tokens, |i| p.attr.store.docs[i].tokens);
        add_residency(out, &key, u64::from(tokens), calls_resident(s, &l.ts));
        if let Some(i) = idx {
            loads.push((l.ts.clone(), i, l.hash));
        }
    }
    loads.sort_by(|a, b| a.0.cmp(&b.0));
    let mut next_load = 0;
    // Skill files (doc versions) the main agent read in the current turn.
    let mut turn_reads: Vec<usize> = Vec::new();
    let mut next_prompt = 0;
    let agent = |c: &Call| if c.subagent { "subagent" } else { "main" };
    let abs = |p: &str| match cwd {
        Some(cwd) if !p.starts_with('/') => format!("{}/{}", cwd.trim_end_matches('/'), p),
        _ => p.to_string(),
    };

    for c in &s.calls {
        while next_load < loads.len() && loads[next_load].0 <= c.ts {
            let (_, i, hash) = loads[next_load];
            let v = p.attr.load(&mut cx, i, hash, &s.texts);
            p.charge(out, s, v, Entry::Load);
            next_load += 1;
        }
        while next_prompt < s.prompts.len() && s.prompts[next_prompt] <= c.ts {
            turn_reads.clear();
            next_prompt += 1;
        }
        if !c.subagent && matches!(c.name.as_str(), "Agent" | "Task") {
            if let Some(d) = s.dispatches.iter().find(|d| d.id == c.id) {
                dispatch(p, &cx, &turn_reads, s, d, &c.input, out);
            }
        }
        let failed = matches!(c.outcome, Some(ToolOutcome::Denied) | Some(ToolOutcome::Error));
        let prompted = c.decided_by.is_some_and(|d| d.is_user_approval());
        out.failed_calls += u64::from(failed);
        out.prompted_calls += u64::from(prompted);
        // Hot line.
        let m = p.attr.call(&cx.active, &c.name, &c.input, cwd, |t| form(&p.map, t, s));
        let hot_now: Vec<Line> = m.as_ref().map(|m| m.lines()).unwrap_or_default();
        if let Some(m) = &m {
            out.considered += 1;
            if hot_now.is_empty() {
                out.unattributed += 1;
                out.ties += u64::from(m.tied());
            }
            let first = out.call_hits.len();
            for part in &m.parts {
                let Match::One((a, l)) = part.found else { continue };
                let Place::Line(line, _) = p.attr.store.place(a, l) else { continue };
                let shape = if c.name == "Bash" {
                    crate::attribute::command::part_shape(&part.part)
                } else {
                    form(&p.map, &part.part, s)
                };
                let path = &p.attr.store.docs[a].key;
                if out.call_hits[first..].iter().any(|h| h.line == line && &h.path == path && h.shape == shape) {
                    continue;
                }
                out.call_hits.push(CallHit {
                    session: s.path.clone(),
                    id: c.id.clone(),
                    tool: c.name.clone(),
                    shape,
                    subagent: c.subagent,
                    path: path.clone(),
                    line,
                });
            }
        }
        for &(a, l) in &hot_now {
            let h = p.hits(out, a, l, agent(c));
            h.actions += 1;
            match c.outcome {
                Some(ToolOutcome::Denied) => h.denials += 1,
                Some(ToolOutcome::Error) => h.errors += 1,
                _ => {}
            }
            h.prompts += u64::from(prompted);
        }
        // Findings: one call is one failure (or prompt), counted on its primary line (its
        // first part's); the lines of its other parts are named as `also`.
        if !hot_now.is_empty() && (failed || prompted) {
            let (a0, l0) = hot_now[0];
            let (spot, via) = spot(p.attr.store.place(a0, l0));
            let key = (p.attr.store.docs[a0].key.clone(), spot);
            let also: Vec<String> = hot_now[1..].iter().map(|&(a, l)| p.label(a, l, a0)).collect();
            let lint = if c.name == "Bash" { p.lint_note(c, &hot_now) } else { None };
            let tally = |t: &mut CallTally| {
                t.add(s, c, via);
                for x in &also {
                    *t.also.entry(x.clone()).or_default() += 1;
                }
                if let Some(n) = &lint {
                    *t.lint.entry(n.clone()).or_default() += 1;
                }
            };
            if failed {
                tally(out.failures.entry(key.clone()).or_default());
            }
            if prompted {
                tally(out.prompts.entry(key).or_default());
            }
        }
        // Reads: Read, and Bash `cat` / `head` / `sed -n` of a steering file or a Bash result
        // showing most of a skill file.
        if ran(c) {
            if matches!(c.name.as_str(), "Read" | "NotebookRead") {
                if let Some(t) = crate::attribute::target_path(&c.name, &c.input, cwd) {
                    if let Some(base) = p.source_of(&t, s) {
                        // The read shows the version on disk: logged text first.
                        let shown = c.read_text.and_then(|(start, h)| s.texts.get(&h).map(|t| (start, t.as_str())));
                        let i = p.attr.read_view(&mut cx, base, shown, s.start());
                        p.charge(out, s, i, Entry::Read);
                        let range = read_range(c, p.attr.store.docs[i].idx.lines.len());
                        p.read(&mut cx, out, s, c, i, range, &t);
                        if !c.subagent && p.attr.store.docs[i].kind == SourceKind::SkillFile {
                            turn_reads.push(i);
                        }
                    }
                }
            } else if c.name == "Bash" {
                let cmd = c.input.get("command").and_then(Value::as_str).unwrap_or("");
                // Files the command names (with the lines it reads), then skill files its
                // output shows (named through a variable, a `cd`, a glob loop; `None`: the
                // lines shown): one read per file per call.
                type FirstAndCount = (u64, Option<u64>);
                let mut reads: Vec<(usize, String, Option<FirstAndCount>)> = Vec::new();
                for (path, off, lim) in bash_reads(cmd) {
                    let t = abs(&path);
                    if let Some(base) = p.source_of(&t, s) {
                        reads.push((base, t, Some((off, lim))));
                    }
                }
                if !c.shown.is_empty() {
                    for (base, keys) in &p.shown_docs {
                        if !reads.iter().any(|r| r.0 == *base) && shown::shows(&c.shown, keys) {
                            let t = p.ctx.root.join(&p.attr.store.docs[*base].key).to_string_lossy().into_owned();
                            reads.push((*base, t, None));
                        }
                    }
                }
                for (base, t, lines_read) in reads {
                    let i = p.attr.view_of(&mut cx, base, s.start());
                    p.charge(out, s, i, Entry::Read);
                    let lines = &p.attr.store.docs[i].idx.lines;
                    let (off, lim) = lines_read.unwrap_or_else(|| {
                        shown::span(&c.shown, lines.iter().map(String::as_str)).map_or((1, None), |(f, n)| (f, Some(n)))
                    });
                    let range = line_range(off, lim, lines.len());
                    p.read(&mut cx, out, s, c, i, range, &t);
                    if !c.subagent && p.attr.store.docs[i].kind == SourceKind::SkillFile {
                        turn_reads.push(i);
                    }
                }
            }
        }
        // The skill's latest hot line, for later edges (after this call's own reads).
        for (a, l) in hot_now {
            if let Some(sd) = &p.attr.store.docs[a].skill_dir {
                cx.hot.insert(sd.clone(), (a, l));
            }
        }
        for (path, l) in &c.grep_hits {
            if let Some(base) = p.source_of(path, s) {
                let i = p.attr.view_of(&mut cx, base, s.start());
                p.hits(out, i, *l, agent(c)).reads += 1;
            }
        }
        // A skill's body enters context at its invocation.
        if c.name == "Skill" && c.outcome != Some(ToolOutcome::Denied) {
            if let Some(base) = p.skill_md_of(c, s) {
                let v = match s.injected_hash.get(&c.id) {
                    Some(&h) => {
                        let v = p.attr.store.logged(base, h, &s.texts);
                        cx.set_view(&p.attr.store, base, v);
                        v
                    }
                    None => p.attr.view_of(&mut cx, base, s.start()),
                };
                p.charge(out, s, v, Entry::Invoke);
                if !c.subagent {
                    let doc = &p.attr.store.docs[base];
                    add_residency(out, &doc.key, u64::from(doc.tokens), calls_resident(s, &c.ts));
                }
                cx.activate(v);
            }
        }
    }
    // Loads after the last call still entered context.
    for &(_, i, hash) in &loads[next_load..] {
        let v = p.attr.load(&mut cx, i, hash, &s.texts);
        p.charge(out, s, v, Entry::Load);
    }
}

/// Dispatch `d` of session `s` (`cx`: the docs in context at it; `turn_reads`: the skill
/// files the main agent read in its turn; `input`: the call's input): on its line
/// ([`Attributor::dispatch`]), else on the one skill file read in the turn, else
/// unattributed.
#[allow(clippy::too_many_arguments)]
fn dispatch(
    p: &Profiler,
    cx: &InContext,
    turn_reads: &[usize],
    s: &Session,
    d: &Dispatch,
    input: &Value,
    out: &mut Attribution,
) {
    let store = &p.attr.store;
    let m = p.attr.dispatch(cx, input);
    let at = match &m {
        Match::One((a, l)) => Some((
            store.docs[*a].key.clone(),
            match store.place(*a, *l) {
                Place::Line(cur, _) => DispatchAt::Line(cur),
                Place::Removed { heading, .. } => DispatchAt::Off(OffLine::Removed(heading.map(|h| h.0))),
                Place::Older => DispatchAt::Off(OffLine::Older),
            },
        )),
        Match::None => {
            let mut keys: Vec<&str> = turn_reads.iter().map(|&i| store.docs[i].key.as_str()).collect();
            keys.sort();
            keys.dedup();
            match keys[..] {
                [one] => Some((one.to_string(), DispatchAt::File)),
                _ => None,
            }
        }
        Match::Tie(_) => None,
    };
    let tied = matches!(m, Match::Tie(_));
    match &at {
        Some(k) => out.dispatches.entry(k.clone()).or_default().add(s, d),
        None => {
            out.dispatches_unattributed.add(s, d);
            out.dispatch_ties += u64::from(tied);
        }
    }
    let (usage, api_calls, agents) = d.spend.as_ref().map_or((Usage::default(), 0, 0), |sp| (sp.usage, sp.api_calls, sp.agents));
    out.dispatch_calls.push(DispatchCall {
        session: s.path.clone(),
        id: d.id.clone(),
        subagent_type: d.subagent_type.clone(),
        description: d.description.clone(),
        requested: d.model.clone().unwrap_or_else(|| INHERIT.into()),
        actual: d.actual(),
        tokens: usage.total(),
        usage,
        api_calls,
        agents,
        at,
        tied,
    });
}

/// Where a line landed, as a findings row's [`Spot`], and how its version was known.
fn spot(place: Place) -> (Spot, Option<Via>) {
    match place {
        Place::Line(l, via) => (Spot::Line(l), via),
        Place::Removed { heading, text, via } => (Spot::Removed { heading, text }, Some(via)),
        Place::Older => (Spot::Older, None),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{json, Value};

    use super::*;
    use crate::attribute::paths::template;
    use crate::profile::collect::{reduce, Attributor};
    use crate::profile::session::{Origin, Session};
    use crate::steering::{self, SteeringConfig};

    const CLAUDE_MD: &str = "# Proj\n\nRun `make check` before commit.\n\nSee `docs/guide.md` for details.\n";
    const SKILL_MD: &str = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\n```\n\nRead `references/a.md` for the format.\nThen `references/b.md` for more.\nMention `references/b.md` here too.\n";

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        write(&r.join("CLAUDE.md"), CLAUDE_MD);
        write(&r.join("docs/guide.md"), "guide\n");
        write(&r.join("skills/foo/SKILL.md"), SKILL_MD);
        write(&r.join("skills/foo/references/a.md"), "1\n2\n3\n4\n5\n");
        write(&r.join("skills/foo/references/b.md"), "b\n");
        write(&r.join("skills/foo/scripts/run.py"), "print(1)\n");
        (d, r)
    }

    fn with_ctx<T>(root: &Path, f: impl FnOnce(&Context) -> T) -> T {
        let model = steering::build(root, &SteeringConfig::default()).unwrap();
        let skills = steering::discover::skills(root).unwrap();
        let ctx = Context { root, model: &model, skills: &skills, ledger: &[] };
        f(&ctx)
    }

    struct Log {
        lines: Vec<String>,
        n: u32,
        cwd: String,
    }

    impl Log {
        fn new(cwd: &str) -> Self {
            Log { lines: Vec::new(), n: 0, cwd: cwd.to_string() }
        }
        fn push(&mut self, mut v: Value) {
            self.n += 1;
            v["timestamp"] = json!(format!("2026-11-01T00:00:{:02}.000Z", self.n));
            v["uuid"] = json!(format!("u{}", self.n));
            v["cwd"] = json!(self.cwd);
            self.lines.push(v.to_string());
        }
        fn startup(&mut self, path: &str, content: &str) {
            self.push(json!({"type":"attachment","attachment":{"type":"instructions","files":[{"path":path,"type":"Project","content":content}]}}));
        }
        fn prompt(&mut self, text: &str) {
            self.push(json!({"type":"user","message":{"role":"user","content":text}}));
        }
        /// One API call making one tool call; `outcome`: ok | error | denied.
        fn call(&mut self, id: &str, name: &str, input: Value, outcome: &str, result: &str) {
            self.push(json!({"type":"assistant","message":{"id":format!("msg-{id}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}));
            let mut r = json!({"type":"user","toolUseResult":{},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":result,"is_error":outcome != "ok"}]}});
            if outcome == "denied" {
                r["permissionDecision"] = json!({"decision":"reject"});
            }
            self.push(r);
        }
        fn invoke(&mut self, id: &str, base: &str, args: &str) {
            self.call(id, "Skill", json!({"skill":"foo","args":args}), "ok", "Launching skill: foo");
            // The body as the working tree has it (`body` when there is no such file).
            let file = std::fs::read_to_string(format!("{base}/SKILL.md")).unwrap_or_else(|_| "body".into());
            let body = crate::profile::session::skill_body(&file);
            self.push(json!({"type":"user","isMeta":true,"sourceToolUseID":id,"message":{"role":"user","content":[{"type":"text","text":format!("Base directory for this skill: {base}\n\n{body}")}]}}));
        }
        /// A Bash call resolved by `decision` (a `permissionDecision` object).
        fn decided(&mut self, id: &str, cmd: &str, decision: Value, result: &str) {
            let reject = decision["decision"] == "reject";
            self.push(json!({"type":"assistant","message":{"id":format!("msg-{id}"),"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":cmd}}]}}));
            self.push(json!({"type":"user","toolUseResult":{},"permissionDecision":decision,
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":result,"is_error":reject}]}}));
        }
        fn invoke_body(&mut self, id: &str, base: &str, body: &str) {
            self.call(id, "Skill", json!({"skill":"foo"}), "ok", "Launching skill: foo");
            self.push(json!({"type":"user","isMeta":true,"sourceToolUseID":id,"message":{"role":"user","content":[{"type":"text","text":format!("Base directory for this skill: {base}\n\n{body}\n\nARGUMENTS: x")}]}}));
        }
        fn api(&mut self, id: &str) {
            self.push(json!({"type":"assistant","message":{"id":id,"content":[{"type":"text","text":"x"}]}}));
        }
        fn compact(&mut self) {
            self.push(json!({"type":"system","subtype":"compact_boundary","content":"Conversation compacted"}));
        }
        fn session(&self) -> Session {
            self.session_with(&[])
        }
        fn session_with(&self, subs: &[crate::trace::SubagentLog]) -> Session {
            let t = crate::trace::decode_claude(&self.lines.join("\n"), Some(subs));
            Session::from_trace(&t, Path::new("s.jsonl"), Origin::Run, 4.0)
        }
    }

    /// A subagent log started by main-log call `call`: one API call on `model` with `input`
    /// uncached and 1 output token.
    fn subagent(id: &str, call: &str, model: &str, input: u64) -> crate::trace::SubagentLog {
        let line = json!({"type":"assistant","message":{"id":format!("msg-{id}"),"model":model,"usage":{"input_tokens":input,"output_tokens":1}}});
        crate::trace::SubagentLog { id: id.into(), tool_use_id: Some(call.into()), text: format!("{line}\n"), ..Default::default() }
    }

    const DISPATCH_SKILL: &str = "---\nname: foo\ndescription: reviews\n---\n# Foo\n\nDispatch a `general-purpose` subagent with [t.md](t.md).\n";
    /// Line 4: the dispatch header, 5: `description:`, 6: `model:`.
    const TEMPLATE: &str = "# T\n\n```\nSubagent (general-purpose):\n  description: \"Review\"\n  model: [MODEL]\n```\n";

    fn dispatch_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        repo_with(&[("skills/foo/SKILL.md", DISPATCH_SKILL), ("skills/foo/t.md", TEMPLATE), ("skills/foo/plain.md", "# Plain\n\nReview it.\n")])
    }

    #[test]
    fn a_dispatch_lands_on_the_template_line_that_set_it_up() {
        let (_d, root) = dispatch_repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        l.call("r1", "Read", json!({"file_path":format!("{r}/skills/foo/t.md")}), "ok", "");
        // With a model: the `model:` line. Without: the header and SKILL.md tie on
        // `general-purpose`; the template, read last, wins.
        l.call("a1", "Agent", json!({"subagent_type":"general-purpose","model":"sonnet","prompt":"p"}), "ok", "done");
        l.call("a2", "Agent", json!({"subagent_type":"general-purpose","prompt":"p"}), "ok", "done");
        let subs = [subagent("x1", "a1", "claude-sonnet-5-5", 100), subagent("x2", "a2", "claude-opus-5-5", 300)];
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session_with(&subs)]));
        let t = "skills/foo/t.md".to_string();
        let b = &a.dispatches[&(t.clone(), DispatchAt::Line(6))];
        assert_eq!((b.calls, &b.requested), (1, &BTreeMap::from([("sonnet".to_string(), 1)])));
        assert_eq!(b.actual["claude-sonnet-5-5"].tokens, 101);
        assert_eq!(
            b.samples,
            BTreeMap::from([(("sonnet".to_string(), "claude-sonnet-5-5".to_string(), "general-purpose".to_string()), (1, 101))])
        );
        let a_like = &a.dispatches[&(t, DispatchAt::Line(4))];
        assert_eq!((a_like.requested.keys().next().unwrap().as_str(), a_like.actual["claude-opus-5-5"].tokens), (INHERIT, 301));
        assert_eq!((a.dispatch_calls.len(), a.dispatches_unattributed.calls), (2, 0));
    }

    #[test]
    fn a_dispatch_no_line_names_lands_on_the_one_file_read_in_its_turn_or_nowhere() {
        let (_d, root) = dispatch_repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        l.call("r1", "Read", json!({"file_path":format!("{r}/skills/foo/plain.md")}), "ok", "");
        l.call("a1", "Agent", json!({"prompt":"p"}), "ok", "done");
        // A new turn: no skill file read in it.
        l.prompt("again");
        l.call("a2", "Agent", json!({"prompt":"p"}), "ok", "done");
        // No subagent log for a2.
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session_with(&[subagent("x1", "a1", "claude-opus-5-5", 9)])]));
        let f = &a.dispatches[&("skills/foo/plain.md".to_string(), DispatchAt::File)];
        assert_eq!((f.calls, f.actual["claude-opus-5-5"].tokens), (1, 10));
        let u = &a.dispatches_unattributed;
        assert_eq!((u.calls, a.dispatch_ties, u.actual[NO_LOG].tokens), (1, 0, 0));
        let calls: Vec<(&str, bool)> = a.dispatch_calls.iter().map(|c| (c.id.as_str(), c.at.is_some())).collect();
        assert_eq!(calls, [("a1", true), ("a2", false)]);
    }

    /// Where each dispatch of `a` landed, in call order: `path:line`, `path` (file), `-`.
    fn placed(a: &Attribution) -> Vec<String> {
        a.dispatch_calls
            .iter()
            .map(|c| match &c.at {
                Some((p, DispatchAt::Line(l))) => format!("{p}:{l}"),
                Some((p, _)) => p.clone(),
                None => "-".into(),
            })
            .collect()
    }

    /// Lines 7: the heading, 10-11: the dispatch lines, 14-16: a paragraph on the model (16
    /// names haiku).
    const PARALLEL_SKILL: &str = "---\nname: foo\ndescription: parallel\n---\n# Foo\n\n### Dispatch in Parallel\n\n```text\nSubagent (general-purpose): \"Fix a\"\nSubagent (general-purpose): \"Fix b\"\n```\n\nSpecify the model explicitly on each dispatch: an omitted model\ninherits the session's model.\nChoose per the Model Selection section; haiku for one-file fixes.\n";

    #[test]
    fn a_dispatch_that_sets_a_model_lands_on_the_prose_about_the_model() {
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", PARALLEL_SKILL)]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        // The paragraph's line naming the call's model family; else the one that talks about
        // the model most; without a model the dispatch lines tie, and their heading takes it.
        l.call("a1", "Agent", json!({"subagent_type":"general-purpose","model":"haiku","prompt":"p"}), "ok", "done");
        l.call("a2", "Agent", json!({"subagent_type":"general-purpose","model":"sonnet","prompt":"p"}), "ok", "done");
        l.call("a3", "Agent", json!({"subagent_type":"general-purpose","prompt":"p"}), "ok", "done");
        // No subagent_type, and no skill file read in this turn: the model is the evidence.
        l.prompt("again");
        l.call("a4", "Agent", json!({"model":"claude-haiku-5-5","prompt":"p"}), "ok", "done");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let s = "skills/foo/SKILL.md";
        assert_eq!(placed(&a), [format!("{s}:16"), format!("{s}:14"), format!("{s}:7"), format!("{s}:16")]);
    }

    /// Lines 6: `model:`, 7: `prompt:`, 8-9: the prompt text.
    const REVIEW_TEMPLATE: &str = "# T\n\n```text\nSubagent (general-purpose):\n  description: \"Review\"\n  model: [MODEL]\n  prompt: |\n    You are a Senior Code Reviewer. Review the work against its plan\n    and report every issue you find with file and line.\n```\n";
    /// Lines 3-4: the instruction for a fix dispatch.
    const FIX_STEP: &str = "# Fix\n\nIf the final review returns findings, dispatch one fix subagent\nwith the complete findings list, not one fixer per finding.\n";

    #[test]
    fn a_dispatch_lands_in_the_block_its_prompt_was_written_from() {
        let (_d, root) = repo_with(&[
            ("skills/foo/SKILL.md", "---\nname: foo\ndescription: d\n---\n# Foo\n\nReview with [t.md](t.md), fix per [fix.md](fix.md).\n"),
            ("skills/foo/t.md", REVIEW_TEMPLATE),
            ("skills/foo/fix.md", FIX_STEP),
        ]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        l.call("r1", "Read", json!({"file_path":format!("{r}/skills/foo/fix.md")}), "ok", "");
        l.call("r2", "Read", json!({"file_path":format!("{r}/skills/foo/t.md")}), "ok", "");
        // The template's prompt, filled in: on its `model:` line.
        let review = "You are a Senior Code Reviewer. Review the work against its plan and report every issue you find with file and line. Range: abc..def";
        l.call("a1", "Agent", json!({"subagent_type":"general-purpose","model":"opus","prompt":review}), "ok", "done");
        // A fix wave written from fix.md: on its line sharing the most, not on the latest
        // `model:` line.
        let fix = "The final review returns findings; fix them all. Here is the complete findings list, not one fixer per finding: 1. x 2. y";
        l.call("a2", "Agent", json!({"subagent_type":"general-purpose","model":"sonnet","prompt":fix}), "ok", "done");
        // A long prompt that shares nothing: the template it did not use is no evidence.
        let other = "Rename every helper in the utils module to snake case, update all of their callers across the package, and run the whole test suite before you report back to me.";
        l.call("a3", "Agent", json!({"model":"sonnet","prompt":other}), "ok", "done");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(placed(&a), ["skills/foo/t.md:6", "skills/foo/fix.md:4", "-"]);
        assert_eq!(a.dispatch_ties, 0);
    }

    fn hits(a: &Attribution, path: &str, line: u32) -> LineHits {
        a.lines.get(&(path.to_string(), line, "main".to_string())).copied().unwrap_or_default()
    }

    fn current_body() -> &'static str {
        crate::profile::session::skill_body(SKILL_MD)
    }

    #[test]
    fn decisions_land_as_prompts_and_failures_on_lines() {
        use crate::parser::DecidedBy;
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke_body("s1", &format!("{r}/skills/foo"), current_body());
        let once = json!({"decision":"accept","source":"user_temporary","grantScope":"once"});
        let session = json!({"decision":"accept","source":"user_temporary","grantScope":"session"});
        let config = json!({"decision":"accept","source":"config","reasonType":"rule"});
        let reject = json!({"decision":"reject","source":"config","reasonCode":"bashMiss:assigned-variable"});
        l.decided("b1", "python3 scripts/run.py add --at 4", once, "ok");
        l.decided("b2", "python3 scripts/run.py add --at 5", session, "ok");
        l.decided("b3", "python3 scripts/run.py list", config, "ok");
        l.decided("b4", &format!("D={r}/skills/foo; python3 $D/scripts/run.py add"), reject.clone(), "A variable set in this command can't be checked before it runs");
        l.decided("b5", "ls /nowhere", reject, "A variable set in this command can't be checked before it runs");
        l.call("b6", "Bash", json!({"command":"python3 scripts/run.py list --x"}), "error", "Exit code 2\nboom: no such list");
        let s = l.session();
        let by: Vec<Option<DecidedBy>> = s.calls.iter().map(|c| c.decided_by).collect();
        assert_eq!(
            by,
            [None, Some(DecidedBy::UserOnce), Some(DecidedBy::UserSession), Some(DecidedBy::Config), Some(DecidedBy::Config), Some(DecidedBy::Config), None]
        );
        assert_eq!(s.calls[6].reason.as_deref(), Some("boom: no such list"));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        assert_eq!((a.failed_calls, a.prompted_calls), (3, 2));
        let md = "skills/foo/SKILL.md".to_string();
        assert_eq!(hits(&a, &md, 8).prompts, 2);
        let p = &a.prompts[&(md.clone(), Spot::Line(8))];
        assert_eq!((p.calls, p.sessions.len()), (2, 1));
        assert_eq!(p.decided_by, BTreeMap::from([("user_once".into(), 1), ("user_session".into(), 1)]));
        let f = &a.failures[&(md.clone(), Spot::Line(8))];
        assert_eq!((f.denied, f.errored), (1, 0));
        // The session's cwd reads as `.`; the reason is the result's first line.
        assert_eq!(f.targets.keys().next().unwrap(), "D=skills/foo; python3 $D/scripts/run.py add");
        assert_eq!(f.reasons.keys().next().unwrap(), "A variable set in this command can't be checked before it runs");
        let e = &a.failures[&(md.clone(), Spot::Line(9))];
        assert_eq!((e.denied, e.errored, e.reasons.keys().next().map(String::as_str)), (0, 1, Some("boom: no such list")));
        // `ls /nowhere` failed but names no line: counted, not placed.
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 2);
    }

    /// A SKILL.md whose fix replaced a `SKILL_DIR=` line: `## Resolving script paths` is
    /// line 7, the `add` command line 12, `list` line 13.
    const FIXED_SKILL: &str = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n## Resolving script paths\n\nDo not set a shell variable; write the absolute path.\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\n```\n";

    fn fixed_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        repo_with(&[
            ("CLAUDE.md", CLAUDE_MD),
            ("skills/foo/SKILL.md", FIXED_SKILL),
            ("skills/foo/scripts/run.py", "print(1)\n"),
        ])
    }

    fn reject() -> Value {
        json!({"decision":"reject","source":"user_reject"})
    }

    #[test]
    fn older_versions_map_through_a_line_diff() {
        let (_d, root) = fixed_repo();
        let r = root.to_string_lossy().into_owned();
        let base = format!("{r}/skills/foo");
        let md = "skills/foo/SKILL.md".to_string();
        let body = |t: &str| t.to_string();
        // Identical: lands on the current line, not counted as mapped.
        let mut same = Log::new(&r);
        same.invoke_body("s1", &base, crate::profile::session::skill_body(FIXED_SKILL));
        same.decided("b1", "python3 scripts/run.py add --at 1", reject(), "no");
        // A line inserted above since: the old line 5 of the body is the current line 12.
        let mut shifted = Log::new(&r);
        let old = "# Foo\n\n## Resolving script paths\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\n```";
        shifted.invoke_body("s1", &base, &body(old));
        shifted.decided("b1", "python3 scripts/run.py add --at 2", reject(), "no");
        shifted.decided("b2", "python3 scripts/run.py list", reject(), "no");
        // The prescribing line was replaced since: removed, under its surviving heading.
        let mut removed = Log::new(&r);
        let old = "# Foo\n\n## Resolving script paths\n\n```bash\nSKILL_DIR=/abs/skills/foo\npython3 \"$SKILL_DIR\"/scripts/run.py add --at 3\npython3 scripts/run.py list\n```";
        removed.invoke_body("s1", &base, &body(old));
        removed.decided("b1", "SKILL_DIR=/abs/skills/foo; python3 \"$SKILL_DIR\"/scripts/run.py add --at 3", reject(), "no");
        // An old CLAUDE.md whose line changed: removed under `# Proj`.
        removed.startup(&format!("{r}/CLAUDE.md"), "# Proj\n\nRun `make check` first.\n");
        removed.decided("m1", "make check", reject(), "no");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[same.session(), shifted.session(), removed.session()]));

        let add = &a.failures[&(md.clone(), Spot::Line(12))];
        assert_eq!((add.calls, add.from_older, add.via_git_time), (2, 1, 0), "{:?}", a.failures.keys().collect::<Vec<_>>());
        let list = &a.failures[&(md.clone(), Spot::Line(13))];
        assert_eq!((list.calls, list.from_older), (1, 1));
        let gone = Spot::Removed {
            heading: Some((7, "## Resolving script paths".into())),
            text: "python3 \"$SKILL_DIR\"/scripts/run.py add --at 3".into(),
        };
        assert_eq!(a.failures[&(md.clone(), gone)].calls, 1);
        let claude = Spot::Removed { heading: Some((1, "# Proj".into())), text: "Run `make check` first.".into() };
        assert_eq!(a.failures[&("CLAUDE.md".to_string(), claude)].calls, 1);
        assert!(!a.failures.keys().any(|k| k.1 == Spot::Line(9)), "never on the fix's line");
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 5);
        // pprof: the same, on lines and off them.
        assert_eq!(hits(&a, &md, 12).denials, 2);
        assert_eq!(hits(&a, &md, 13).denials, 1);
        assert_eq!(a.off_lines[&(md.clone(), OffLine::Removed(Some(7)), "main".into())].denials, 1);
        assert_eq!(a.off_lines[&("CLAUDE.md".into(), OffLine::Removed(Some(1)), "main".into())].denials, 1);
    }

    #[test]
    fn a_version_with_no_text_stays_under_the_file() {
        let (_d, root) = fixed_repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke_body("s1", &format!("{r}/skills/foo"), "# Foo\n\nan older body");
        l.decided("b1", "python3 scripts/run.py add --at 3", reject(), "no");
        // Its text is dropped: only the hash is known, and no commit has it.
        let mut s = l.session();
        s.texts.clear();
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        let md = "skills/foo/SKILL.md".to_string();
        assert_eq!(a.failures[&(md.clone(), Spot::Older)].calls, 1);
        assert!(a.lines.is_empty(), "{:?}", a.lines);
        assert_eq!(a.off_lines[&(md, OffLine::Older, "main".into())].denials, 1);
    }

    #[test]
    fn a_read_of_an_older_skill_file_maps_its_lines() {
        let (_d, root) = repo_with(&[
            ("skills/foo/SKILL.md", "---\nname: foo\ndescription: d\n---\n# Foo\n\nRead `references/a.md`.\n"),
            ("skills/foo/references/a.md", "# A\n\nnew first\none\ntwo\n"),
        ]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        // Claude Code's numbered result: the file as it was (`one` on line 3, now line 4).
        let path = format!("{r}/skills/foo/references/a.md");
        l.call("r1", "Read", json!({ "file_path": path }), "ok", "     1→# A\n     2→\n     3→one\n     4→gone\n");
        let s = l.session();
        assert_eq!(s.calls[1].read_text.map(|r| r.0), Some(1));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        let f = "skills/foo/references/a.md";
        assert_eq!((hits(&a, f, 1).reads, hits(&a, f, 2).reads, hits(&a, f, 4).reads), (1, 1, 1));
        assert_eq!((hits(&a, f, 3).reads, hits(&a, f, 5).reads), (0, 0), "lines the session never saw");
        assert_eq!(a.off_lines[&(f.to_string(), OffLine::Removed(Some(1)), "main".into())].reads, 1);
    }

    #[test]
    fn a_session_is_charged_for_the_version_it_read() {
        // Since the session's read: a line added (4), one removed, one edited (6).
        let (_d, root) = repo_with(&[
            ("skills/foo/SKILL.md", "---\nname: foo\ndescription: d\n---\n# Foo\n\nRead `references/a.md`.\n"),
            ("skills/foo/references/a.md", "# A\n\nkept one\nadded line\nkept two\nedited NEW\n"),
        ]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        let path = format!("{r}/skills/foo/references/a.md");
        let shown = "     1→# A\n     2→\n     3→kept one\n     4→removed line\n     5→kept two\n     6→edited OLD\n";
        l.call("r1", "Read", json!({ "file_path": path }), "ok", shown);
        // A second session read the working tree's text.
        let mut l2 = Log::new(&r);
        l2.invoke("s1", &format!("{r}/skills/foo"), "");
        let now = "     1→# A\n     2→\n     3→kept one\n     4→added line\n     5→kept two\n     6→edited NEW\n";
        l2.call("r1", "Read", json!({ "file_path": path }), "ok", now);
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session(), l2.session()]));
        let t = &a.held[&("skills/foo/references/a.md".to_string(), Entry::Read)];
        let old = Held::Mapped {
            lines: [1, 2, 3, 5].into_iter().collect(),
            removed: vec![(Some(1), "removed line".into()), (Some(1), "edited OLD".into())],
        };
        assert_eq!(t.versions, [(old, 1), (Held::Current, 1)]);
        assert!(a.held.contains_key(&("skills/foo/SKILL.md".to_string(), Entry::Invoke)));
        assert!(a.on_current.is_empty(), "every version was known");
        let c = crate::profile::render::ChargedText::of(&a);
        assert_eq!((c.entries, c.other_version, c.on_current), (4, 1, 0));
    }

    #[test]
    fn a_version_of_unknown_text_is_charged_on_the_current_text_and_said_so() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), "an older CLAUDE.md\n");
        l.prompt("go");
        let mut s = l.session();
        // The log names a hash whose text it does not hold, and no commit has it.
        s.texts.clear();
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s.clone()]));
        assert_eq!(a.held[&("CLAUDE.md".to_string(), Entry::Load)].versions, [(Held::Unknown, 1)]);
        assert_eq!(a.on_current.iter().map(|(_, f)| f.as_str()).collect::<Vec<_>>(), ["CLAUDE.md"]);
        let c = crate::profile::render::ChargedText::of(&a);
        assert_eq!((c.entries, c.on_current, c.on_current_sessions), (1, 1, 1));
        assert!(c.summary().ends_with("1 of unknown text charged as the working tree's (1 session: CLAUDE.md)"), "{}", c.summary());
    }

    fn git(root: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-10-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-10-01T00:00:00Z")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(st.success());
    }

    #[test]
    fn with_nothing_logged_the_version_comes_from_git_by_time() {
        let old = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n```bash\npython3 scripts/run.py add --at 3\n```\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", old), ("skills/foo/scripts/run.py", "print(1)\n")]);
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["-c", "commit.gpgsign=false", "commit", "-q", "--no-verify", "-m", "v1"]);
        // Edited after the sessions: two lines inserted above the command.
        let md = root.join("skills/foo/SKILL.md");
        std::fs::write(&md, FIXED_SKILL.replace("python3 scripts/run.py list\n", "")).unwrap();
        let later = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_900_000_000);
        std::fs::File::options().write(true).open(&md).unwrap().set_modified(later).unwrap();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        // An invocation with no injected body logged.
        l.call("s1", "Skill", json!({"skill":"foo"}), "ok", "Launching skill: foo");
        l.decided("b1", "python3 scripts/run.py add --at 3", reject(), "no");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let t = &a.failures[&("skills/foo/SKILL.md".to_string(), Spot::Line(12))];
        assert_eq!((t.calls, t.from_older, t.via_git_time), (1, 1, 1), "{:?}", a.failures.keys().collect::<Vec<_>>());
    }

    #[test]
    fn session_outcomes_api_calls_and_compactions() {
        let mut l = Log::new("/w");
        l.call("t1", "Bash", json!({"command":"ls"}), "denied", "no");
        l.call("t2", "Bash", json!({"command":"false"}), "error", "exit 1");
        // One API response split over two lines with the same message id.
        l.api("m1");
        l.api("m1");
        l.compact();
        l.call("t3", "Grep", json!({"pattern":"x","path":"/w/a.md","output_mode":"content"}), "ok", "3:x\n4-ctx\n9:x");
        l.call("t4", "Grep", json!({"pattern":"x","output_mode":"content"}), "ok", "sub/b.md:12:x\nsub/b.md-13-y\n/abs/c.md:2:z");
        let s = l.session();
        let out: Vec<_> = s.calls.iter().map(|c| c.outcome).collect();
        assert_eq!(
            out,
            [Some(ToolOutcome::Denied), Some(ToolOutcome::Error), Some(ToolOutcome::Success), Some(ToolOutcome::Success)]
        );
        assert_eq!(s.api_calls.len(), 5, "t1, t2, m1 (once), t3, t4");
        assert_eq!(s.compactions.len(), 1);
        assert_eq!(s.calls[2].grep_hits, [("/w/a.md".to_string(), 3), ("/w/a.md".to_string(), 9)]);
        assert_eq!(s.calls[3].grep_hits, [("/w/sub/b.md".to_string(), 12), ("/abs/c.md".to_string(), 2)]);
    }

    #[test]
    fn denied_script_call_lands_on_its_prescribing_line() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), CLAUDE_MD);
        // Before the skill is in context: nothing to match.
        l.call("t0", "Bash", json!({"command":format!("python3 {r}/skills/foo/scripts/run.py add --at 1")}), "ok", "");
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.call("t2", "Bash", json!({"command":format!("python3 {r}/skills/foo/scripts/run.py add --at 5")}), "denied", "no");
        l.call("t3", "Bash", json!({"command":"SKILL_DIR=x; python3 \"$SKILL_DIR\"/scripts/run.py list"}), "error", "boom");
        l.call("t4", "Bash", json!({"command":"make check"}), "ok", "");
        l.call("t5", "Bash", json!({"command":"python3 scripts/run.py remove"}), "ok", "");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let add = hits(&a, "skills/foo/SKILL.md", 8);
        assert_eq!((add.actions, add.denials, add.errors), (1, 1, 0));
        let list = hits(&a, "skills/foo/SKILL.md", 9);
        assert_eq!((list.actions, list.denials, list.errors), (1, 0, 1));
        assert_eq!(hits(&a, "CLAUDE.md", 3).actions, 1, "make check");
        // t0 (not in context yet) and t5 (a subcommand no line shares).
        assert_eq!((a.considered, a.unattributed, a.ties), (5, 2, 0));
    }

    #[test]
    fn ties_are_unattributed_and_unique_refs_make_edges() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.call("t2", "Read", json!({"file_path":format!("{r}/skills/foo/references/b.md")}), "ok", "b");
        l.call("t3", "Read", json!({"file_path":format!("{r}/skills/foo/references/a.md")}), "ok", "a");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!((a.unattributed, a.ties), (1, 1), "b.md is named on two lines");
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 12).actions, 1);
        let edges: Vec<_> = a.edges.iter().map(|((f, l, t), n)| (f.as_str(), *l, t.as_str(), *n)).collect();
        // b.md's two naming lines tie: its edge goes to the heading enclosing both (`# Foo`).
        assert_eq!(
            edges,
            [("skills/foo/SKILL.md", 5, "skills/foo/references/b.md", 1), ("skills/foo/SKILL.md", 12, "skills/foo/references/a.md", 1)]
        );
    }

    #[test]
    fn ranged_read_counts_only_its_lines() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.call("t1", "Read", json!({"file_path":format!("{r}/skills/foo/references/a.md"),"offset":2,"limit":2}), "ok", "");
        l.call("t2", "Read", json!({"file_path":format!("{r}/CLAUDE.md")}), "ok", "");
        l.call("t3", "Read", json!({"file_path":format!("{r}/CLAUDE.md"),"offset":4}), "denied", "");
        l.call("t4", "Grep", json!({"pattern":"x","path":format!("{r}/CLAUDE.md"),"output_mode":"content"}), "ok", "5:See");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "skills/foo/references/a.md", n).reads).collect();
        assert_eq!(reads, [0, 1, 1, 0, 0]);
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "CLAUDE.md", n).reads).collect();
        assert_eq!(reads, [1, 1, 1, 1, 2], "whole file once, the denied read never, a grep hit on 5");
    }

    #[test]
    fn compaction_cuts_residency() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), CLAUDE_MD);
        l.api("m1");
        l.api("m2");
        l.compact();
        l.api("m3");
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.api("m4");
        let s = l.session();
        let (a, claude, skill) = with_ctx(&root, |ctx| {
            let tok = |p: &str| u64::from(ctx.model.source(Path::new(p)).unwrap().tokens);
            (attribute(ctx, &[s]), tok("CLAUDE.md"), tok("skills/foo/SKILL.md"))
        });
        let c = a.residency["CLAUDE.md"];
        assert_eq!(c.loads, 1);
        assert_eq!(c.weighted, (claude * 125 + claude * 10).div_ceil(100), "m1, m2; cut at the compaction");
        let k = a.residency["skills/foo/SKILL.md"];
        assert_eq!((k.loads, k.weighted), (1, (skill * 125).div_ceil(100)), "only m4 after the Skill call's API call");
    }

    #[test]
    fn installed_sessions_keep_no_prompt_text() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new("/elsewhere/proj");
        l.prompt("SECRET-PROMPT please do the thing");
        l.invoke("t1", &format!("{r}/skills/foo"), "SECRET-ARGS");
        l.call("t2", "Grep", json!({"pattern":"x","path":"/elsewhere/proj","output_mode":"content"}), "ok", "notes.md:1:SECRET-HIT");
        l.call("t3", "Read", json!({"file_path":format!("{r}/skills/foo/references/a.md")}), "ok", "1");
        let skills = steering::discover::skills(&root).unwrap();
        let mut attr = Attributor::new(&root, &skills, None);
        let (s, _) = reduce(l.session(), &mut attr).expect("attributed");
        let dump = format!("{s:?}");
        assert!(!dump.contains("SECRET"), "{dump}");
        assert_eq!(s.calls.len(), 2, "the Skill call and the read of its file");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        assert_eq!(hits(&a, "skills/foo/references/a.md", 1).reads, 1);
        assert_eq!(Labels::of(&l.session()).arm, None);
    }

    /// A repo of `files`, canonicalized.
    fn repo_with(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        for (p, s) in files {
            write(&r.join(p), s);
        }
        (d, r)
    }

    fn bash(l: &mut Log, id: &str, cmd: &str) {
        l.call(id, "Bash", json!({ "command": cmd }), "ok", "");
    }

    #[test]
    fn heredoc_bodies_and_data_fences_are_not_commands() {
        let md = "# P\n\n```yaml\nassertions:\n  - tool: Bash\n```\n\n```bash\ntee notes.txt <<'EOF'\nmake deploy\nEOF\nmake check\n```\n\n```json\n{\"run\": \"npm test\"}\n```\n";
        let (_d, root) = repo_with(&[("CLAUDE.md", md)]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), md);
        // A heredoc writing YAML: its body is data, never a command.
        bash(&mut l, "t1", "cat > t.yaml <<'EOF'\nassertions:\n  - tool: Bash\nEOF");
        bash(&mut l, "t2", "cat > t.yaml <<-EOF\n\tassertions:\n\tEOF");
        // A line in a heredoc body of the doc prescribes nothing.
        bash(&mut l, "t3", "make deploy");
        // A JSON fence is not a command line.
        bash(&mut l, "t4", "npm test");
        bash(&mut l, "t5", "make check");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let hot: Vec<_> = a.lines.iter().filter(|(_, h)| h.actions > 0).map(|((p, l, _), h)| (p.as_str(), *l, h.actions)).collect();
        assert_eq!(hot, [("CLAUDE.md", 12, 1)], "only make check");
        assert_eq!((a.considered, a.unattributed), (5, 4));
        // A heredoc body is data; a here-string has no body.
        assert_eq!(bash_reads("cat <<EOF\ncat x.md\nEOF\ncat y.md"), [("y.md".to_string(), 1, None)]);
        assert_eq!(bash_reads("cat <<< \"$x\"\ncat z.md"), [("z.md".to_string(), 1, None)]);
    }

    #[test]
    fn comments_and_flagless_words_prescribe_nothing() {
        // Line 4: a comment in a shell fence; 5: a command with a trailing comment; 8: prose
        // naming `claude --print`.
        let md = "# P\n\n```bash\n# go tool pprof -top out.pb.gz\nmake check  # fast\n```\n\nIt runs `claude --print`.\n";
        let (_d, root) = repo_with(&[("CLAUDE.md", md)]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), md);
        bash(&mut l, "t1", "go tool pprof -top x.pb.gz");
        bash(&mut l, "t2", "make check");
        bash(&mut l, "t3", "claude --version");
        bash(&mut l, "t4", "claude --print hi");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let hot: Vec<_> = a.lines.iter().filter(|(_, h)| h.actions > 0).map(|((p, l, _), h)| (p.as_str(), *l, h.actions)).collect();
        assert_eq!(hot, [("CLAUDE.md", 5, 1), ("CLAUDE.md", 8, 1)]);
        assert_eq!((a.considered, a.unattributed), (4, 2));
    }

    #[test]
    fn directory_refs_never_claim_the_files_under_them() {
        let md = "# P\n\n### Modules (`src/`)\n\nGenerated code lives in `gen/`.\n\nThe entry is `src/lib.rs`.\n";
        let (_d, root) = repo_with(&[("CLAUDE.md", md), ("src/lib.rs", ""), ("src/x.rs", ""), ("gen/a.rs", "")]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), md);
        l.call("t1", "Edit", json!({"file_path":format!("{r}/src/x.rs")}), "ok", "");
        l.call("t2", "Write", json!({"file_path":format!("{r}/gen/a.rs")}), "ok", "");
        l.call("t3", "Edit", json!({"file_path":format!("{r}/src/lib.rs")}), "ok", "");
        l.call("t4", "Glob", json!({"pattern":"*.rs","path":format!("{r}/gen")}), "ok", "");
        // The heading names `src/`, but a heading prescribes nothing.
        l.call("t5", "Grep", json!({"pattern":"x","path":format!("{r}/src")}), "ok", "");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(hits(&a, "CLAUDE.md", 3).actions, 0);
        assert_eq!(hits(&a, "CLAUDE.md", 5).actions, 1, "the Glob of gen/ itself");
        assert_eq!(hits(&a, "CLAUDE.md", 7).actions, 1, "the edit of the file it names");
        assert_eq!((a.considered, a.unattributed, a.ties), (5, 3, 0));
    }

    #[test]
    fn flags_pick_the_line_with_the_same_flag_set_or_tie() {
        let skill = "---\nname: foo\ndescription: d\n---\n# Foo\n\n```bash\npython3 scripts/run.py add \\\n  --cron \"x\" \\\n  --name P \\\n  --prompt \"p\"\n\npython3 scripts/run.py add \\\n  --at \"<time>\" \\\n  --prompt \"p\"\n```\n\n```bash\npython3 scripts/run.py add \\\n  --at \"2099-01-01\" --prompt \"t\" --name ProofTest\n```\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", skill), ("skills/foo/scripts/run.py", "")]);
        let r = root.to_string_lossy().into_owned();
        let at = |cmd: &str| {
            let mut l = Log::new(&r);
            l.invoke("t1", &format!("{r}/skills/foo"), "");
            bash(&mut l, "t2", &format!("python3 {r}/skills/foo/scripts/run.py {cmd}"));
            let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
            let hot: Vec<u32> = a.lines.iter().filter(|(_, h)| h.actions > 0).map(|((_, l, _), _)| *l).collect();
            (hot, a.ties)
        };
        // Values (placeholder or literal) never matter; the flag set does.
        assert_eq!(at("add --at 2027-06-11T08:57 --name Y --prompt Z"), (vec![19], 0), "all three flags");
        assert_eq!(at("add --at 2027 --prompt Z"), (vec![13], 0), "no flag the command lacks");
        assert_eq!(at("add --at 2027"), (vec![13], 0), "fewest flags the command lacks");
        // `--name` alone: two lines share it and each has two flags the command lacks.
        assert_eq!(at("add --name Y"), (vec![], 1));
    }

    #[test]
    fn template_refs_match_and_beat_directory_refs() {
        let skill = "---\nname: foo\ndescription: d\n---\n# Foo\n\nDon't edit `rules/` by hand.\n\nWrite the filter to `rules/proposed/YYYY-MM-DD.xml`.\n\nOne note per topic in `notes/<topic>.md`.\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", skill), ("rules/.keep", "")]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.call("t2", "Write", json!({"file_path":format!("{r}/rules/proposed/2026-11-30.xml")}), "ok", "");
        l.call("t3", "Write", json!({"file_path":format!("{r}/rules/other.xml")}), "ok", "");
        l.call("t4", "Write", json!({"file_path":format!("{r}/notes/cron.md")}), "ok", "");
        l.call("t5", "Write", json!({"file_path":format!("{r}/notes/sub/cron.md")}), "ok", "");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 7).actions, 0);
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 9).actions, 1);
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 11).actions, 1, "a placeholder stays within one segment");
        assert_eq!((a.considered, a.unattributed), (4, 2));

        let t = |p: &str| template(p).map(|r| r.as_str().to_string());
        assert_eq!(t("src/lib.rs"), None);
        assert_eq!(t("skills/foo/<file>"), None, "nothing literal left to anchor on");
        assert_eq!(t("a/{x}.md").as_deref(), Some(r"^a/[^/]+\.md$"));
        assert_eq!(t("logs/*.json").as_deref(), Some(r"^logs/[^/]*\.json$"));
        assert_eq!(t("plans/YYYY-Www.md").as_deref(), Some(r"^plans/\d{4}\-W\d{2}\.md$"));
        assert!(template("rules/proposed/YYYY-MM-DD.xml").unwrap().is_match("rules/proposed/2026-11-30.xml"));
    }

    #[test]
    fn each_script_command_of_a_compound_call_lands_on_its_line() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        let run = format!("python3 {r}/skills/foo/scripts/run.py");
        bash(&mut l, "t2", &format!("{run} add --at 1; echo ok && {run} list | head -3"));
        // A `;` inside quotes does not split.
        bash(&mut l, "t3", &format!("{run} add --at \"9;30\""));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 8).actions, 2);
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 9).actions, 1);
        assert_eq!((a.considered, a.unattributed), (2, 0));
    }

    #[test]
    fn tied_edges_follow_the_section_of_the_latest_hot_line() {
        let skill = "---\nname: foo\ndescription: d\n---\n# Foo\n\n## Add\n```bash\npython3 scripts/run.py add --at 3\n```\nDetails in `references/b.md`.\n\n## List\n```bash\npython3 scripts/run.py list\n```\nDetails in `references/b.md`.\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", skill), ("skills/foo/scripts/run.py", ""), ("skills/foo/references/b.md", "b\n")]);
        let r = root.to_string_lossy().into_owned();
        let run = format!("python3 {r}/skills/foo/scripts/run.py");
        let b = format!("{r}/skills/foo/references/b.md");
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        // No hot line yet: the heading enclosing both.
        l.call("t2", "Read", json!({ "file_path": b }), "ok", "b");
        bash(&mut l, "t3", &format!("{run} list"));
        l.call("t4", "Read", json!({ "file_path": b }), "ok", "b");
        bash(&mut l, "t5", &format!("{run} add --at 4"));
        // A Bash `cat` is a read like Read, edge included.
        bash(&mut l, "t6", &format!("cat {b}"));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let edges: Vec<_> = a.edges.iter().map(|((f, l, _), n)| (f.as_str(), *l, *n)).collect();
        assert_eq!(edges, [("skills/foo/SKILL.md", 5, 1), ("skills/foo/SKILL.md", 11, 1), ("skills/foo/SKILL.md", 17, 1)]);
    }

    #[test]
    fn bash_cat_head_and_sed_read_steering_lines() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        bash(&mut l, "t1", "cat CLAUDE.md");
        bash(&mut l, "t2", &format!("head -n 2 {r}/skills/foo/references/a.md && sed -n '4,5p' skills/foo/references/a.md"));
        bash(&mut l, "t3", "head -3 skills/foo/references/a.md > /dev/null; cat > CLAUDE.md <<EOF\nx\nEOF");
        l.call("t4", "Bash", json!({"command":"cat skills/foo/references/b.md"}), "denied", "");
        l.api("m1");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "skills/foo/references/a.md", n).reads).collect();
        assert_eq!(reads, [2, 2, 1, 1, 1]);
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "CLAUDE.md", n).reads).collect();
        assert_eq!(reads, [1; 5], "the cat, not the heredoc write");
        assert_eq!(hits(&a, "skills/foo/references/b.md", 1).reads, 0, "denied");
        assert_eq!(a.residency["skills/foo/references/a.md"].loads, 3);
        assert_eq!(bash_reads("sed -n 3p x.md; head -c 10 y.md; sed 's/a/b/' z.md"), [("x.md".to_string(), 3, Some(1))]);
    }

    #[test]
    fn a_bash_result_showing_a_skill_file_reads_it() {
        let x = "# X\n\nResolve the reviewer before any review call.\nPin the model and the reasoning effort.\nNever send the raw prompt twice in one round.\nKeep the thread id for the follow-up call.\n";
        let y = "# Y\n\nAppend the full raw reviewer response verbatim.\nRecord the score and the verdict on one line.\nList the actions taken since the last round.\nClose the round with its status line.\n";
        let (_d, root) = repo_with(&[
            ("skills/foo/SKILL.md", "---\nname: foo\ndescription: d\n---\n# Foo\n\nRead `references/x.md`.\n"),
            ("skills/foo/references/x.md", x),
            ("skills/foo/references/y.md", y),
        ]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        // A variable path: the whole of x.md.
        l.call("b1", "Bash", json!({"command":"R=skills/foo/references; cat $R/x.md"}), "ok", x);
        // A glob loop cut by truncation: the end of y.md only, a read of lines 4-6.
        let cut = format!("=== x.md\n# X\n... [900 characters truncated] ...\n{}", y.lines().skip(3).collect::<Vec<_>>().join("\n"));
        l.call("b2", "Bash", json!({"command":"cd skills/foo/references && for f in *.md; do echo \"=== $f\"; cat \"$f\"; done"}), "ok", &cut);
        // A literal path is read once, not again for its output.
        l.call("b3", "Bash", json!({"command":"cat skills/foo/references/x.md"}), "ok", x);
        // Partial views through a variable: one line, not a read.
        l.call("b4", "Bash", json!({"command":"R=skills/foo/references; grep -h verbatim $R/y.md"}), "ok", "Append the full raw reviewer response verbatim.");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let (fx, fy) = ("skills/foo/references/x.md", "skills/foo/references/y.md");
        let reads = |f: &str| (1..=6).map(|n| hits(&a, f, n).reads).collect::<Vec<_>>();
        assert_eq!(reads(fx), [2; 6]);
        assert_eq!(reads(fy), [0, 0, 0, 1, 1, 1]);
        let held = |f: &str| a.held.get(&(f.to_string(), Entry::Read)).map_or(0, HeldTally::total);
        assert_eq!((held(fx), held(fy)), (2, 1));
        // The read put x.md in context: its edge from SKILL.md.
        assert_eq!(a.edges.get(&("skills/foo/SKILL.md".into(), 7, fx.into())), Some(&2));
    }

    /// Shapes from a proof run, after the skill's fix: the session saw a body that set
    /// `SKILL_DIR` once (old line 8) and had a plugin check (old 14) and a grep (old 18); the
    /// fix removed all three and kept the `add` examples (old 24/27, now 16/19).
    const PROOF_FIXED: &str = "---\nname: foo\ndescription: d\n---\n# Foo\n\n## Check\n\n```bash\npython3 scripts/run.py status\n```\n\n## Register\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --cron \"x\" --prompt p\n\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --at \"t\" --prompt p\n```\n";
    const PROOF_OLD_BODY: &str = "# Foo\n\n```bash\nSKILL_DIR=/absolute/path/to/foo\n```\n\n## Check\n\n```bash\nclaude plugin details foo 2>&1\n```\n\n```bash\ngrep -A5 Start ~/.cfg | grep -q foo\n```\n\n## Register\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --cron \"x\" --prompt p\n\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --at \"t\" --prompt p\n```";

    fn proof_log(r: &str) -> Log {
        let mut l = Log::new(r);
        l.invoke_body("s1", &format!("{r}/skills/foo"), PROOF_OLD_BODY);
        let no = "This command requires approval";
        // The construct lint flags at old :8, plus the plugin check and the grep: one call.
        l.decided("b1", &format!("SKILL_DIR={r}/skills/foo; ls \"$SKILL_DIR\"; claude plugin details foo 2>&1 | head -20; grep -A5 Start ~/.cfg | grep -q foo && echo ok"), reject(), no);
        // Absolute path, no variable: the `--at` line, and no lint finding.
        l.decided("b2", &format!("python3 {r}/skills/foo/scripts/run.py add --at 2027 --prompt x"), reject(), no);
        // Another variable name, set and used: the `--at` line; the doc set its variable at old :8.
        l.decided("b3", &format!("D={r}/skills/foo; python3 $D/scripts/run.py add --at 2027 --prompt x"), reject(), no);
        // Prescribed by nothing.
        l.decided("b4", "ls /nowhere", reject(), no);
        l
    }

    #[test]
    fn a_compound_call_is_one_failure_on_its_first_part_and_names_the_removed_variable_line() {
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", PROOF_FIXED), ("skills/foo/scripts/run.py", "")]);
        let r = root.to_string_lossy().into_owned();
        let a = with_ctx(&root, |ctx| attribute(ctx, &[proof_log(&r).session()]));
        let md = "skills/foo/SKILL.md".to_string();
        let plugin = Spot::Removed { heading: Some((7, "## Check".into())), text: "claude plugin details foo 2>&1".into() };
        let t = &a.failures[&(md.clone(), plugin)];
        assert_eq!(t.calls, 1);
        assert_eq!(t.also, BTreeMap::from([("old line 18, removed since".to_string(), 1)]));
        assert_eq!(t.lint, BTreeMap::from([("variable set at old line 8, removed since".to_string(), 1)]));
        let add = &a.failures[&(md.clone(), Spot::Line(19))];
        assert_eq!((add.calls, add.from_older), (2, 2));
        assert_eq!(add.lint, BTreeMap::from([("variable set at old line 8, removed since".to_string(), 1)]), "b3 only");
        // One call is one failure: the rows sum to the traced calls; b4 is untraced.
        assert_eq!(a.failed_calls, 4);
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 3);
        assert_eq!(a.failures.len(), 2, "the grep part is an `also`, not a row");
        // pprof still sees each part on its line.
        assert_eq!(a.off_lines[&(md, OffLine::Removed(Some(7)), "main".into())].denials, 2);
    }

    #[test]
    fn run_evidence_names_the_lines_profile_names() {
        let (d, root) = repo_with(&[("skills/foo/SKILL.md", PROOF_FIXED), ("skills/foo/scripts/run.py", "")]);
        let r = root.to_string_lossy().into_owned();
        let l = proof_log(&r);
        let log = d.path().join("run.jsonl");
        std::fs::write(&log, l.lines.join("\n")).unwrap();
        let calls = crate::parser::parse_jsonl_file(&log).unwrap();
        let trace = crate::trace::read_claude(&log, std::time::Duration::ZERO).unwrap();
        let skills = [crate::evidence::InstalledSkill { name: "foo".into(), source: root.join("skills/foo") }];
        let ev = crate::evidence::analyze(crate::evidence::EvidenceInput {
            calls: &calls,
            trace: Some(&trace),
            skills: &skills,
            ..Default::default()
        });
        type Named = (usize, bool, Vec<String>, Option<String>);
        let got: Vec<Option<Named>> = ev
            .denials
            .iter()
            .map(|d| d.prescribed.as_ref().map(|p| (p.line, p.removed, p.also.clone(), p.needs_approval_at.clone())))
            .collect();
        let old8 = Some("SKILL.md old line 8, removed since".to_string());
        assert_eq!(
            got,
            [
                Some((14, true, vec!["SKILL.md old line 18, removed since".to_string()], old8.clone())),
                Some((19, false, vec![], None)),
                Some((19, false, vec![], old8)),
                None,
            ]
        );
        assert_eq!(ev.denials[1].prescribed.as_ref().unwrap().needs_approval, None, "no variable in the call: no lint");
        let notes = ev.notes(false);
        assert!(notes[0].contains("SKILL.md old line 14 (removed since) (foo) prescribes `claude plugin details foo 2>&1`; also SKILL.md old line 18, removed since; variable set at SKILL.md old line 8, removed since"), "{notes:?}");
        assert!(!notes[1].contains("lint"), "{notes:?}");
    }
}
