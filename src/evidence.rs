//! Run evidence: facts about one agent run, read from its session log, that explain a
//! result the assertions alone do not.
//!
//! - `skill_not_invoked`: the test installs skills and none of them fired, so failing
//!   assertions may be a trigger problem rather than the skill's content.
//! - `script_errors`: a command running a file under an installed skill's `scripts/` ended
//!   in an error, even when every assertion passed.
//! - `denials`: denied tool calls with the reason Claude Code gave; for a Bash call, the
//!   line of an installed skill's docs (`SKILL.md`, `references/**/*.md`) that prescribed
//!   it, by [`crate::steering::prescribe`] (the function `profile` attributes with, so the two
//!   never disagree): each simple command of a compound call on its own line, the first
//!   primary; and the `needs-approval` lint finding that predicted the denial, only when the
//!   call exhibits its construct (for a variable, where the docs set it).
//! - `outside_reads`: Read / Grep / Glob / Bash reads of paths outside the workspace.
//! - `unused_allow_rules`: `allowed_tools` entries that matched no call that ran; those
//!   that matched only denied calls are also in `allow_rules_only_denied`.
//!
//! A fact computed from a tool call checks its outcome: a denied call is not a read, a
//! skill invocation, or a use of an allow rule.
//!
//! These are facts (design doc §6.2), never pass/fail inputs. They are attached to the
//! [`TestReport`](crate::report::TestReport) and summarized into the run ledger.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::parser::{ToolCall, ToolOutcome};
use crate::steering::prescribe::{self, Doc};
pub(crate) use crate::steering::prescribe::{mentions, mentions_script};
use crate::steering::shell::{self, uses_shell_vars};
#[cfg(test)]
use crate::steering::prescribe::subcommand_after;
#[cfg(test)]
use crate::steering::shell::wildcard;

pub use crate::steering::shell::rule_matches;

/// A skill a test installs into its workspace through `context:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledSkill {
    /// The skill name (`name:` frontmatter, else the directory name).
    pub name: String,
    /// Where the skill's files come from (absolute).
    pub source: PathBuf,
}

impl InstalledSkill {
    /// Files under the skill's `scripts/`, as `scripts/<rel>` with `/` separators.
    pub fn scripts(&self) -> Vec<String> {
        let dir = self.source.join("scripts");
        let mut out: Vec<String> = walkdir::WalkDir::new(&dir)
            .follow_links(true)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| {
                let rel = e.path().strip_prefix(&self.source).ok()?;
                Some(rel.to_string_lossy().replace('\\', "/"))
            })
            .collect();
        out.sort();
        out
    }

    /// Every file of the skill, relative to its directory.
    pub fn files(&self) -> Vec<String> {
        walkdir::WalkDir::new(&self.source)
            .follow_links(true)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| Some(e.path().strip_prefix(&self.source).ok()?.to_string_lossy().replace('\\', "/")))
            .collect()
    }

    /// The skill's docs, relative to its directory: `SKILL.md`, then `references/**/*.md`
    /// in path order.
    pub fn docs(&self) -> Vec<String> {
        let mut refs: Vec<String> = walkdir::WalkDir::new(self.source.join("references"))
            .follow_links(true)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "md"))
            .filter_map(|e| Some(e.path().strip_prefix(&self.source).ok()?.to_string_lossy().replace('\\', "/")))
            .collect();
        refs.sort();
        let mut out = vec!["SKILL.md".to_string()];
        out.extend(refs);
        out
    }
}

/// The name a skill directory is invoked by: `name:` in its `SKILL.md`, else the dir name.
/// Same rule as [`crate::steering::discover::skills`].
pub fn skill_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
    crate::steering::markdown::frontmatter(&text)
        .and_then(|fm| fm.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .filter(|n| !n.trim().is_empty())
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
}

/// The skills in `set`, a directory of skill directories, as `(name, dir)`. A directory
/// named `skills` (`.claude/skills` too) is found by [`crate::steering::discover::skills`]
/// from its parent; any other name is read directly, with the same naming rule.
#[cfg(feature = "yaml")]
fn skills_in(set: &Path) -> Vec<(String, PathBuf)> {
    if set.file_name().is_some_and(|n| n == "skills") {
        if let Some(root) = set.parent() {
            let found = crate::steering::discover::skills(root).unwrap_or_default();
            return found
                .into_iter()
                .filter(|s| s.dir.parent() == Some(Path::new("skills")))
                .map(|s| (s.name, root.join(s.dir)))
                .collect();
        }
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(set)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("SKILL.md").is_file())
        .collect();
    dirs.sort();
    dirs.into_iter().filter_map(|d| Some((skill_name(&d)?, d))).collect()
}

/// The skills a test's `context:` installs: entries whose workspace path is
/// `.claude/skills/<name>` (one skill) or `.claude/skills` (each skill under it). `from:`
/// entries come from the test's directory, the others from the fixture.
#[cfg(feature = "yaml")]
pub fn installed_skills(
    test_opts: &crate::yaml::TestOptions,
    test_dir: &Path,
    fixture: Option<&Path>,
) -> Vec<InstalledSkill> {
    use crate::yaml::ContextEntry;
    let skills_dir = Path::new(".claude").join("skills");
    let mut out: Vec<InstalledSkill> = Vec::new();
    for entry in &test_opts.context {
        let ws = entry.path();
        let source = match entry {
            ContextEntry::From { from, .. } => test_dir.join(from),
            _ => match fixture {
                Some(fx) => fx.join(ws),
                None => continue,
            },
        };
        let dirs: Vec<(String, PathBuf)> = if ws == skills_dir {
            skills_in(&source)
        } else if ws.parent() == Some(skills_dir.as_path()) {
            skill_name(&source).map(|n| (n, source)).into_iter().collect()
        } else {
            continue;
        };
        for (name, d) in dirs {
            if !out.iter().any(|s| s.name == name) {
                let source = d.canonicalize().unwrap_or(d);
                out.push(InstalledSkill { name, source });
            }
        }
    }
    out
}

/// A command running a skill script that ended in an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptError {
    pub skill: String,
    /// `scripts/<rel>`.
    pub script: String,
    pub command: String,
}

/// Where a skill's docs prescribe the command shape a denied call used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prescribed {
    pub skill: String,
    /// The doc, relative to the skill directory (`SKILL.md`, `references/x.md`).
    pub file: String,
    /// The line in the working tree; with `removed`, the line of the version the session
    /// saw (from its log), changed or deleted since.
    pub line: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    /// The line as the session saw it.
    pub text: String,
    /// Both use (or both avoid) shell variables / substitutions: the agent copied the form.
    pub same_shape: bool,
    /// What the match rests on: `script`, ``subcommand `add` ``, `` `--at` ``, `same shape`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub basis: Vec<String>,
    /// A `needs-approval` lint finding predicted the denial: Claude Code's `bashMissKind`
    /// for it (`assigned-variable`, ...). Set only when the call itself exhibits the
    /// construct (it sets a variable it uses, ...), never because the line has a finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<String>,
    /// Where that finding is (`SKILL.md:53`, where the variable is set) when not on `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval_at: Option<String>,
    /// The lines the call's other simple commands landed on (`SKILL.md:77`; another skill's
    /// as `other:SKILL.md:12`): the same call, named once with its primary `line`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
    /// Other lines that run the same subcommand but match the call less well, best first
    /// (`SKILL.md:103`): what `line` was chosen over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<String>,
}

/// A denied tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Denial {
    pub tool: String,
    /// The command (Bash) or path the call targeted.
    pub target: String,
    /// The tool_result text Claude Code returned.
    pub reason: String,
    /// `permissionDecision.reasonCode` (e.g. `bashMiss:too-complex`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prescribed: Option<Prescribed>,
    /// When no single line prescribes the call: the lines that match it equally well.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tied: Vec<String>,
}

/// A read of a path outside the workspace. Denied calls are not reads (the isolation
/// held); a call that ran and ended in an error is (grep exits 1 after reading).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideRead {
    pub tool: String,
    /// The path, with the home directory shown as `~`.
    pub path: String,
}

/// Facts about one run (see the module docs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Evidence {
    /// Skills the test installed (empty when it installs none, or runs without context).
    pub skills_installed: Vec<String>,
    /// `skill` params of Skill tool calls that were not denied, in order.
    pub skills_invoked: Vec<String>,
    /// The test installs skills and none of them was invoked.
    pub skill_not_invoked: bool,
    pub script_errors: Vec<ScriptError>,
    pub denials: Vec<Denial>,
    pub outside_reads: Vec<OutsideRead>,
    /// `allowed_tools` entries that matched no call that ran (denied calls not counted).
    pub unused_allow_rules: Vec<String>,
    /// Of `unused_allow_rules`, the ones that matched only denied calls.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_rules_only_denied: Vec<String>,
    /// Total tokens, deduplicated by message id (main session and subagents).
    pub tokens: Option<u64>,
}

/// Inputs of [`analyze`].
#[derive(Debug, Clone, Copy, Default)]
pub struct EvidenceInput<'a> {
    /// Parsed tool calls (canonical names, with outcomes).
    pub calls: &'a [ToolCall],
    /// The session log (subagent logs are read from `<log stem>/subagents/`).
    pub session_log: Option<&'a Path>,
    /// The workspace the agent ran in.
    pub workdir: Option<&'a Path>,
    pub skills: &'a [InstalledSkill],
    /// The resolved `allowed_tools`.
    pub allowed_tools: &'a [String],
}

/// What [`analyze`] needs from the raw session JSONL: tool_result text and denial codes
/// by tool_use id, and the log text itself (for tokens).
#[derive(Debug, Default)]
struct LogFacts {
    results: HashMap<String, (String, Option<String>)>,
    tokens: Option<u64>,
}

fn read_log_facts(log: &Path) -> LogFacts {
    let mut texts = Vec::new();
    if let Ok(t) = std::fs::read_to_string(log) {
        texts.push(t);
    } else {
        return LogFacts::default();
    }
    let sub = log.with_extension("").join("subagents");
    if let Ok(rd) = std::fs::read_dir(&sub) {
        let mut files: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        texts.extend(files.iter().filter_map(|f| std::fs::read_to_string(f).ok()));
    }
    let all = texts.join("\n");
    LogFacts { results: tool_results(&all), tokens: Some(crate::trigger::session_tokens(&all)) }
}

/// `tool_use_id -> (result text, permissionDecision.reasonCode)` from session JSONL.
fn tool_results(log: &str) -> HashMap<String, (String, Option<String>)> {
    let mut out = HashMap::new();
    for line in log.lines() {
        if !line.contains("\"tool_result\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let code = v
            .pointer("/permissionDecision/reasonCode")
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else { continue };
        for b in blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else { continue };
            let text = match b.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            let code = crate::reasons::code(code.as_deref(), &text);
            out.insert(id.to_string(), (text, code));
        }
    }
    out
}

/// `a, b, c` or `a, b, c and 2 more`.
fn list_some(items: &[String], n: usize) -> String {
    let head = items[..items.len().min(n)].join(", ");
    match items.len().saturating_sub(n) {
        0 => head,
        k => format!("{head} and {k} more"),
    }
}

fn str_param<'a>(call: &'a ToolCall, key: &str) -> Option<&'a str> {
    call.params.get(key).and_then(Value::as_str)
}

/// The skill, command or path a call targets, for display.
fn target_of(call: &ToolCall) -> String {
    call.target().to_string()
}

/// One version of one skill doc, as [`prescribe`] reads it.
struct DocEntry {
    skill: String,
    /// The doc, relative to the skill directory.
    rel: String,
    /// The skill's directory name (to recognize a read of the doc by its path).
    dir: String,
    /// Index of the working tree's version of this doc.
    base: usize,
    doc: Doc,
    /// Its `needs-approval` constructs ([`shell::doc_asks`]).
    asks: Vec<(usize, shell::Ask)>,
    /// For a version the session saw that differs from the working tree's: per line
    /// (0-based), the current line it is unchanged as ([`crate::profile::versions::line_map`]).
    map: Option<Vec<Option<u32>>>,
}

/// The docs of the installed skills, and the versions of them the session saw.
struct SkillDocs {
    docs: Vec<DocEntry>,
    /// Files of the skills, relative to their dirs (`scripts/x.py`, `references/a.md`).
    scripts: Vec<String>,
    /// Per skill dir name: its source dir (for git history).
    sources: HashMap<String, PathBuf>,
    /// What the session log shows of the docs: by tool_use id, a Skill call's injected
    /// SKILL.md body (`(1, hash, text)`) or a Read's text (`(first line, hash, text)`).
    logged: HashMap<String, (u32, u64, String)>,
}

impl SkillDocs {
    fn new(skills: &[InstalledSkill], session: Option<&crate::profile::session::Session>) -> SkillDocs {
        let mut docs = Vec::new();
        let mut scripts: Vec<String> = Vec::new();
        let mut sources = HashMap::new();
        for s in skills {
            for f in s.files() {
                if f.contains('/') && !scripts.contains(&f) {
                    scripts.push(f);
                }
            }
            let dir = s.source.file_name().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
            sources.insert(dir.clone(), s.source.clone());
            for rel in s.docs() {
                let Ok(text) = std::fs::read_to_string(s.source.join(&rel)) else { continue };
                let base = docs.len();
                docs.push(DocEntry {
                    skill: s.name.clone(),
                    rel,
                    dir: dir.clone(),
                    base,
                    doc: Doc::markdown(&text),
                    asks: shell::doc_asks(&text),
                    map: None,
                });
            }
        }
        scripts.sort();
        let mut logged = HashMap::new();
        if let Some(s) = session {
            for c in &s.calls {
                if let Some(t) = s.injected_hash.get(&c.id).and_then(|h| s.texts.get(h).map(|t| (*h, t))) {
                    logged.insert(c.id.clone(), (1, t.0, t.1.clone()));
                }
                if let Some((start, h)) = c.read_text {
                    if let Some(t) = s.texts.get(&h) {
                        logged.insert(c.id.clone(), (start, h, t.clone()));
                    }
                }
            }
        }
        SkillDocs { docs, scripts, sources, logged }
    }

    /// The version of doc `base` that `text` (from line `start`) is: the working tree's when
    /// it agrees with it there, else a new version mapped onto it through a line diff. A
    /// SKILL.md body is numbered as a file ([`crate::profile::versions::skill_version`]).
    fn version(&mut self, base: usize, start: u32, hash: u64, text: &str, body: bool) -> usize {
        use crate::profile::session::{skill_body, text_hash};
        let cur = &self.docs[base].doc.lines;
        let (text, start) = if body {
            let current = cur.join("\n");
            if text_hash(skill_body(&current)) == hash {
                return base;
            }
            let src = self.sources.get(&self.docs[base].dir).cloned().unwrap_or_default();
            let mut history = crate::profile::versions::History::new(&src);
            crate::profile::versions::skill_version(&mut history, "./SKILL.md", hash, text, &current)
        } else {
            let off = start.max(1) as usize - 1;
            if text.lines().enumerate().all(|(k, l)| cur.get(off + k).is_some_and(|c| c.trim_end() == l.trim_end())) {
                return base;
            }
            (text.to_string(), start.max(1))
        };
        let full = format!("{}{text}", "\n".repeat(start as usize - 1));
        let old: Vec<&str> = text.lines().collect();
        let cur: Vec<&str> = cur.iter().map(String::as_str).collect();
        let mut map = vec![None; start as usize - 1];
        map.extend(crate::profile::versions::line_map(&old, &cur));
        let b = &self.docs[base];
        let entry = DocEntry {
            skill: b.skill.clone(),
            rel: b.rel.clone(),
            dir: b.dir.clone(),
            base,
            doc: Doc::markdown(&full),
            asks: shell::doc_asks(&full),
            map: Some(map),
        };
        self.docs.push(entry);
        self.docs.len() - 1
    }

    /// The docs `call` (one that ran) brings into context, as `profile` has it: a skill's
    /// `SKILL.md` at its invocation, a doc at a read of it (Read, or a Bash read); each in
    /// the version the session log shows, when it shows one.
    fn activate(&mut self, active: &mut Vec<usize>, call: &ToolCall) {
        let logged = call.id.as_ref().and_then(|id| self.logged.get(id)).cloned();
        let mut bases: Vec<usize> = Vec::new();
        let mut body = false;
        if call.name == "Skill" {
            if let Some(name) = str_param(call, "skill") {
                let name = name.trim_start_matches('/');
                bases = (0..self.docs.len())
                    .filter(|&i| {
                        let d = &self.docs[i];
                        d.base == i && d.rel == "SKILL.md" && crate::trigger::skill_matches(name, &d.skill)
                    })
                    .collect();
                body = true;
            }
        } else {
            let paths: Vec<String> = match call.name.as_str() {
                "Read" => str_param(call, "file_path").into_iter().map(str::to_string).collect(),
                "Bash" => str_param(call, "command").map(crate::fluent::shell_reads::bash_reads).unwrap_or_default(),
                _ => Vec::new(),
            };
            for p in paths {
                for (i, d) in self.docs.iter().enumerate() {
                    let tail = format!("{}/{}", d.dir, d.rel);
                    if d.base == i && (p == tail || p.ends_with(&format!("/{tail}"))) {
                        bases.push(i);
                    }
                }
            }
        }
        for base in bases {
            let v = match &logged {
                Some((start, hash, text)) if logs_text(call) => self.version(base, *start, *hash, text, body),
                _ => base,
            };
            active.retain(|&a| self.docs[a].base != base);
            active.push(v);
        }
    }

    /// Line `l` of doc `d` in the working tree: `Some(current line)`, None when changed or
    /// removed since.
    fn current(&self, d: usize, l: u32) -> Option<u32> {
        match &self.docs[d].map {
            None => Some(l),
            Some(m) => m.get(l as usize - 1).copied().flatten(),
        }
    }

    /// Line `l` of doc `d` as named from a note on skill `skill`: `SKILL.md:77`,
    /// `other:SKILL.md:12`, `SKILL.md old line 53, removed since`.
    fn name(&self, d: usize, l: u32, skill: &str) -> String {
        let e = &self.docs[d];
        let f = if e.skill == skill { e.rel.clone() } else { format!("{}:{}", e.skill, e.rel) };
        match self.current(d, l) {
            Some(c) => format!("{f}:{c}"),
            None => format!("{f} old line {l}, removed since"),
        }
    }

    /// The prescribing line of denied Bash command `cmd` (`reason`: the denial text and
    /// code) among the `active` docs, per [`prescribe::prescribe`]; None when no part lands
    /// on a line.
    fn prescribed(&self, active: &[usize], cmd: &str, reason: &str) -> (Option<Prescribed>, Vec<String>) {
        let views: Vec<prescribe::DocRef> = active.iter().map(|&i| self.docs[i].doc.view()).collect();
        let p = prescribe::prescribe(&views, cmd, &self.scripts);
        let lines: Vec<(usize, u32)> = p.lines().into_iter().map(|(d, l)| (active[d], l)).collect();
        let Some(&(d0, l0)) = lines.first() else {
            let tied: Vec<(usize, u32)> = p.tied_lines().into_iter().map(|(d, l)| (active[d], l)).collect();
            // One skill: bare file names; several: every name carries its skill.
            let skill = match tied.first() {
                Some(&(d0, _)) if tied.iter().all(|&(d, _)| self.docs[d].skill == self.docs[d0].skill) => self.docs[d0].skill.clone(),
                _ => String::new(),
            };
            return (None, tied.into_iter().map(|(d, l)| self.name(d, l, &skill)).collect());
        };
        let e0 = &self.docs[d0];
        let also = lines[1..].iter().map(|&(d, l)| self.name(d, l, &e0.skill)).collect();
        let others = p.primary_others().into_iter().map(|(d, l)| self.name(active[d], l, &e0.skill)).collect();
        // The lint finding that predicted it: only for a construct the call exhibits.
        let ex = prescribe::exhibited(cmd, reason);
        let mut needs_approval = None;
        let mut needs_approval_at = None;
        if !ex.is_empty() {
            let mut seen: Vec<usize> = Vec::new();
            for &(d, _) in &lines {
                if seen.contains(&d) {
                    continue;
                }
                seen.push(d);
                let ls: Vec<u32> = lines.iter().filter(|x| x.0 == d).map(|x| x.1).collect();
                if let Some((at, ask)) = prescribe::predicted_ask(&ex, &self.docs[d].asks, &ls) {
                    needs_approval = Some(ask.kind.code().to_string());
                    if (d, *at as u32) != (d0, l0) {
                        needs_approval_at = Some(self.name(d, *at as u32, &e0.skill));
                    }
                    break;
                }
            }
        }
        let text = e0.doc.lines[l0 as usize - 1].trim().to_string();
        let current = self.current(d0, l0);
        let prescribed = Some(Prescribed {
            skill: e0.skill.clone(),
            file: e0.rel.clone(),
            line: current.unwrap_or(l0) as usize,
            removed: current.is_none(),
            same_shape: uses_shell_vars(&text) == uses_shell_vars(cmd),
            text,
            basis: p.primary_basis(),
            needs_approval,
            needs_approval_at,
            also,
            others,
        });
        (prescribed, Vec::new())
    }
}

/// Whether a logged text belongs to the doc a call activates: a Skill call's body, or a
/// Read's result (a Bash read logs no text).
fn logs_text(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "Skill" | "Read")
}

/// The skill scripts `cmd` runs: `(skill, scripts/<rel>)`.
fn scripts_in(cmd: &str, skills: &[(&InstalledSkill, Vec<String>)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (s, scripts) in skills {
        for sc in scripts {
            if mentions_script(cmd, sc) {
                out.push((s.name.clone(), sc.clone()));
            }
        }
    }
    out
}

fn home_dir() -> Option<String> {
    dirs::home_dir().map(|h| h.to_string_lossy().trim_end_matches('/').to_string())
}

/// `path` with the home directory written as `~`.
fn tilde(path: &str, home: Option<&str>) -> String {
    match home {
        Some(h) if path == h => "~".into(),
        Some(h) if path.starts_with(&format!("{h}/")) => format!("~{}", &path[h.len()..]),
        _ => path.to_string(),
    }
}

/// Paths a call reads: the path params of read tools, the file operands of Bash readers
/// (`~/` and `$HOME/` expanded first).
fn read_paths(call: &ToolCall, home: Option<&str>) -> Vec<String> {
    match call.name.as_str() {
        "Read" => str_param(call, "file_path").into_iter().map(str::to_string).collect(),
        "NotebookRead" => str_param(call, "notebook_path").into_iter().map(str::to_string).collect(),
        "Grep" | "Glob" | "LS" => str_param(call, "path").into_iter().map(str::to_string).collect(),
        "Bash" => {
            let Some(cmd) = str_param(call, "command") else { return Vec::new() };
            let cmd = match home {
                Some(h) => {
                    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                    let re = RE.get_or_init(|| {
                        regex::Regex::new(r#"(^|[\s=:'"(<])(?:~|\$HOME|\$\{HOME\})/"#).unwrap()
                    });
                    re.replace_all(cmd, |c: &regex::Captures| format!("{}{h}/", &c[1])).into_owned()
                }
                None => cmd.to_string(),
            };
            crate::fluent::shell_reads::bash_reads(&cmd)
        }
        _ => Vec::new(),
    }
}

/// The absolute (lexically normalized) form of `path` (absolute, or relative to
/// `workdir`) when it is outside `workdir`.
fn outside(path: &str, forms: &[String], workdir: &Path) -> Option<String> {
    if path.is_empty() || path.starts_with("/dev/") {
        return None;
    }
    let abs = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{}/{}", workdir.to_string_lossy().trim_end_matches('/'), path)
    };
    let abs = crate::paths::normalize_lexical(&abs);
    crate::paths::relativize_with(&abs, forms).is_none().then_some(abs)
}

/// Compute the evidence of one run.
pub fn analyze(input: EvidenceInput<'_>) -> Evidence {
    let facts = input.session_log.map(read_log_facts).unwrap_or_default();
    let home = home_dir();
    let skill_scripts: Vec<(&InstalledSkill, Vec<String>)> = input.skills.iter().map(|s| (s, s.scripts())).collect();
    let session = match (input.session_log, input.skills.is_empty()) {
        (Some(log), false) => crate::profile::session::parse_file(log, crate::profile::session::Origin::Run, 4.0).ok(),
        _ => None,
    };
    let mut docs = SkillDocs::new(input.skills, session.as_ref());
    let mut active: Vec<usize> = Vec::new();

    let mut ev = Evidence {
        skills_installed: input.skills.iter().map(|s| s.name.clone()).collect(),
        tokens: facts.tokens,
        ..Default::default()
    };
    for call in input.calls {
        if call.name == "Skill" && !call.is_denied() {
            if let Some(s) = str_param(call, "skill") {
                ev.skills_invoked.push(s.to_string());
            }
        }
    }
    ev.skill_not_invoked = !input.skills.is_empty()
        && !input
            .skills
            .iter()
            .any(|s| ev.skills_invoked.iter().any(|i| crate::trigger::skill_matches(i, &s.name)));

    let forms = input.workdir.map(crate::paths::workdir_forms).unwrap_or_default();
    let mut seen_reads = HashSet::new();
    for call in input.calls {
        let cmd = if call.name == "Bash" { str_param(call, "command") } else { None };
        match call.outcome {
            Some(ToolOutcome::Error) => {
                if let Some(cmd) = cmd {
                    for (skill, script) in scripts_in(cmd, &skill_scripts) {
                        ev.script_errors.push(ScriptError { skill, script, command: cmd.to_string() });
                    }
                }
            }
            Some(ToolOutcome::Denied) => {
                let (reason, reason_code) = call
                    .id
                    .as_ref()
                    .and_then(|id| facts.results.get(id))
                    .cloned()
                    .unwrap_or_default();
                let target = target_of(call);
                let (prescribed, tied) = cmd
                    .map(|cmd| docs.prescribed(&active, cmd, &format!("{reason}\n{}", reason_code.as_deref().unwrap_or(""))))
                    .unwrap_or_default();
                ev.denials.push(Denial { tool: call.name.clone(), target, reason, reason_code, prescribed, tied });
            }
            _ => docs.activate(&mut active, call),
        }
        if let (Some(w), false) = (input.workdir, call.is_denied()) {
            for p in read_paths(call, home.as_deref()) {
                if let Some(abs) = outside(&p, &forms, w) {
                    let shown = tilde(&abs, home.as_deref());
                    if seen_reads.insert((call.name.clone(), shown.clone())) {
                        ev.outside_reads.push(OutsideRead { tool: call.name.clone(), path: shown });
                    }
                }
            }
        }
    }
    for r in input.allowed_tools {
        let (mut any, mut ran) = (false, false);
        for c in input.calls.iter().filter(|c| rule_matches(r, c, input.workdir)) {
            any = true;
            ran |= !c.is_denied();
        }
        if !ran {
            ev.unused_allow_rules.push(r.clone());
            if any {
                ev.allow_rules_only_denied.push(r.clone());
            }
        }
    }
    ev
}

fn short(s: &str, n: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > n {
        format!("{}…", one.chars().take(n).collect::<String>())
    } else {
        one
    }
}

impl Evidence {
    /// True when there is nothing to report.
    pub fn is_quiet(&self) -> bool {
        !self.skill_not_invoked
            && self.script_errors.is_empty()
            && self.denials.is_empty()
            && self.outside_reads.is_empty()
            && self.unused_allow_rules.is_empty()
    }

    /// One line per fact, for text output. `passed` is the run's result.
    pub fn notes(&self, passed: bool) -> Vec<String> {
        let mut out = Vec::new();
        if self.skill_not_invoked {
            out.push(format!(
                "skill not invoked ({}) — failures below may be a trigger problem, not the skill's content",
                self.skills_installed.join(", ")
            ));
        }
        for e in &self.script_errors {
            out.push(format!(
                "{} ({}) exited with an error in a {} run: `{}`",
                e.script,
                e.skill,
                if passed { "passing" } else { "failing" },
                short(&e.command, 100)
            ));
        }
        for d in &self.denials {
            let mut line = format!("denied: {} `{}`", d.tool, short(&d.target, 100));
            if let Some(p) = &d.prescribed {
                let at = if p.removed {
                    format!("{} old line {} (removed since)", p.file, p.line)
                } else {
                    format!("{}:{}", p.file, p.line)
                };
                if p.same_shape && !p.removed {
                    line.push_str(&format!(" — the form {at} prescribes ({})", p.skill))
                } else {
                    line.push_str(&format!(" — {at} ({}) prescribes `{}`", p.skill, short(&p.text, 80)))
                }
            }
            if let Some(p) = &d.prescribed {
                if !p.also.is_empty() {
                    line.push_str(&format!("; also {}", p.also.join(", ")));
                }
                match (&p.needs_approval, &p.needs_approval_at) {
                    (Some(k), Some(at)) if k == shell::AskKind::AssignedVariable.code() && at.ends_with("removed since") => {
                        line.push_str(&format!("; variable set at {at}"))
                    }
                    (Some(k), Some(at)) if k == shell::AskKind::AssignedVariable.code() => {
                        line.push_str(&format!("; variable set at {at} (lint: needs-approval)"))
                    }
                    (Some(_), Some(at)) => line.push_str(&format!("; {at} (lint: needs-approval)")),
                    (Some(_), None) => line.push_str(" (lint: needs-approval)"),
                    _ => {}
                }
            }
            if let Some(p) = d.prescribed.as_ref().filter(|p| !p.basis.is_empty()) {
                line.push_str(&format!("; matched by {}", p.basis.join(" + ")));
            }
            if let Some(p) = d.prescribed.as_ref().filter(|p| !p.others.is_empty()) {
                line.push_str(&format!(" (over {})", list_some(&p.others, 3)));
            }
            if !d.tied.is_empty() {
                line.push_str(&format!(" — no single line: {} match equally", list_some(&d.tied, 4)));
            }
            if !d.reason.is_empty() {
                line.push_str(&format!(" [{}]", short(&d.reason, 90)));
            }
            out.push(line);
        }
        for r in &self.outside_reads {
            out.push(format!("read outside the workspace: {} ({}, isolation leak)", r.path, r.tool));
        }
        for r in &self.unused_allow_rules {
            if self.allow_rules_only_denied.contains(r) {
                out.push(format!("allow rule matched only denied calls: {r}"));
            } else {
                out.push(format!("allow rule matched no call: {r}"));
            }
        }
        out
    }
}

/// Unix seconds now.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `path` relative to `root` when inside it.
pub fn rel_to(root: &Path, path: &Path) -> PathBuf {
    let root_c = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let p = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    p.strip_prefix(&root_c).map(Path::to_path_buf).unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, params: Value, outcome: Option<ToolOutcome>, id: &str) -> ToolCall {
        ToolCall {
            name: name.into(),
            params,
            timestamp: "2026-01-01T00:00:00Z".into(),
            id: Some(id.into()),
            outcome,
            agent: None,
        }
    }

    fn skill_dir(root: &Path) -> InstalledSkill {
        let d = root.join("skills/planner");
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::create_dir_all(d.join("references")).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            "---\nname: planner\ndescription: x\n---\n# Planner\n\nRun:\n\n```bash\nSKILL_DIR=/x; python3 \"$SKILL_DIR\"/scripts/plan.py --go\n```\n",
        )
        .unwrap();
        std::fs::write(d.join("references/more.md"), "```\npython3 scripts/plan.py --plain\n```\n").unwrap();
        std::fs::write(d.join("scripts/plan.py"), "print(1)").unwrap();
        InstalledSkill { name: "planner".into(), source: d }
    }

    fn log_with(dir: &Path, lines: &[Value]) -> PathBuf {
        let p = dir.join("s.jsonl");
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        std::fs::write(&p, text.join("\n")).unwrap();
        p
    }

    fn denial_line(id: &str, text: &str, code: &str) -> Value {
        json!({"type":"user","permissionDecision":{"decision":"reject","reasonCode":code},"toolDenialKind":"user-rejected",
               "message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":true,"content":text}]}})
    }

    #[test]
    fn scripts_denials_and_skill_invocation() {
        let d = tempfile::tempdir().unwrap();
        let s = skill_dir(d.path());
        let ws = d.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let log = log_with(
            d.path(),
            &[
                denial_line("t2", "A variable in this command can't be checked before it runs", "bashMiss:too-complex"),
                json!({"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"output_tokens":5}}}),
                json!({"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"output_tokens":5}}}),
            ],
        );
        // Docs prescribe only once in context: here read (not invoked).
        let read = |rel: &str, id: &str| {
            call("Read", json!({ "file_path": format!(".claude/skills/planner/{rel}") }), Some(ToolOutcome::Success), id)
        };
        let calls = vec![
            read("SKILL.md", "r1"),
            call("Bash", json!({"command": "python3 .claude/skills/planner/scripts/plan.py"}), Some(ToolOutcome::Error), "t1"),
            call(
                "Bash",
                json!({"command": "SKILL_DIR=.claude/skills/planner; python3 \"$SKILL_DIR\"/scripts/plan.py"}),
                Some(ToolOutcome::Denied),
                "t2",
            ),
            call("Bash", json!({"command": "python3 scripts/plan.pyc"}), Some(ToolOutcome::Error), "t3"),
        ];
        let skills = [s];
        let ev = analyze(EvidenceInput {
            calls: &calls,
            session_log: Some(&log),
            workdir: Some(&ws),
            skills: &skills,
            allowed_tools: &[],
        });
        assert!(ev.skill_not_invoked);
        assert_eq!(ev.tokens, Some(15));
        assert_eq!(ev.script_errors.len(), 1, "{:?}", ev.script_errors);
        assert_eq!(ev.script_errors[0].script, "scripts/plan.py");
        assert_eq!(ev.denials.len(), 1);
        let dn = &ev.denials[0];
        assert_eq!(dn.reason_code.as_deref(), Some("bashMiss:too-complex"));
        let p = dn.prescribed.as_ref().unwrap();
        assert_eq!((p.file.as_str(), p.line, p.same_shape), ("SKILL.md", 10, true));
        let notes = ev.notes(true);
        assert!(notes[0].starts_with("skill not invoked"), "{notes:?}");
        assert!(notes[1].contains("scripts/plan.py (planner) exited with an error in a passing run"), "{notes:?}");
        assert!(notes[2].contains("the form SKILL.md:10 prescribes"), "{notes:?}");
        // The prescribing line sets a variable it then uses: lint predicted this denial.
        assert_eq!(p.needs_approval.as_deref(), Some("assigned-variable"));
        assert!(notes[2].contains("prescribes (planner) (lint: needs-approval)"), "{notes:?}");

        // Invoked via the Skill tool: no note.
        let mut calls = calls;
        calls.push(call("Skill", json!({"skill": "planner"}), Some(ToolOutcome::Success), "t4"));
        let ev = analyze(EvidenceInput { calls: &calls, skills: &skills, ..Default::default() });
        assert!(!ev.skill_not_invoked);
        assert_eq!(ev.skills_invoked, ["planner"]);

        // A plain-form denial picks the plain-form doc line.
        let plain = [
            read("SKILL.md", "r1"),
            read("references/more.md", "r2"),
            call("Bash", json!({"command": "python3 scripts/plan.py"}), Some(ToolOutcome::Denied), "t9"),
        ];
        let ev = analyze(EvidenceInput { calls: &plain, skills: &skills, ..Default::default() });
        let p = ev.denials[0].prescribed.as_ref().unwrap();
        assert_eq!((p.file.as_str(), p.line), ("references/more.md", 2));
        assert_eq!(p.needs_approval, None);
        assert!(!ev.notes(false)[0].contains("lint:"));
    }

    #[test]
    fn outside_reads_and_allow_rules() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let home = home_dir().unwrap();
        let calls = vec![
            call("Read", json!({"file_path": format!("{home}/.claude/settings.json")}), Some(ToolOutcome::Success), "a"),
            call("Read", json!({"file_path": ws.join("src/a.rs").to_string_lossy()}), Some(ToolOutcome::Success), "b"),
            call("Bash", json!({"command": "cat ~/.zshrc && head -5 ../secret.txt && cat ok.txt"}), Some(ToolOutcome::Success), "c"),
            call("Bash", json!({"command": "cd out && python3 /x/terminus.py --tz UTC"}), Some(ToolOutcome::Success), "d"),
            call("Read", json!({"file_path": "/dev/null"}), Some(ToolOutcome::Success), "e"),
        ];
        let allowed: Vec<String> = ["Bash(python3 *terminus.py*)", "Bash(npm test:*)", "Read", "WebFetch(domain:x.com)"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let ev = analyze(EvidenceInput { calls: &calls, workdir: Some(&ws), allowed_tools: &allowed, ..Default::default() });
        let paths: Vec<&str> = ev.outside_reads.iter().map(|r| r.path.as_str()).collect();
        let parent = d.path().canonicalize().unwrap().join("secret.txt");
        assert_eq!(paths, ["~/.claude/settings.json", "~/.zshrc", &tilde(&parent.to_string_lossy(), Some(&home))]);
        assert_eq!(ev.unused_allow_rules, ["Bash(npm test:*)", "WebFetch(domain:x.com)"]);
        assert!(ev.notes(true).iter().any(|n| n == "read outside the workspace: ~/.claude/settings.json (Read, isolation leak)"));
    }

    #[test]
    fn denied_calls_feed_no_fact_but_the_denial() {
        let d = tempfile::tempdir().unwrap();
        let s = skill_dir(d.path());
        let ws = d.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let home = home_dir().unwrap();
        let denied = Some(ToolOutcome::Denied);
        let calls = vec![
            call("Skill", json!({"skill": "planner"}), denied, "a"),
            call("Read", json!({"file_path": format!("{home}/.ssh/id_rsa")}), denied, "b"),
            call("Bash", json!({"command": "cat ~/.zshrc"}), denied, "c"),
            call("Bash", json!({"command": "python3 scripts/plan.py --plain"}), denied, "d"),
            // Error outcomes ran: grep exits 1 after reading.
            call("Bash", json!({"command": "grep x ~/.gitconfig"}), Some(ToolOutcome::Error), "e"),
        ];
        let allowed: Vec<String> = ["Skill", "Read", "Bash(grep *)"].iter().map(|s| s.to_string()).collect();
        let skills = [s];
        let ev = analyze(EvidenceInput {
            calls: &calls,
            workdir: Some(&ws),
            skills: &skills,
            allowed_tools: &allowed,
            ..Default::default()
        });
        // Not an invocation.
        assert!(ev.skills_invoked.is_empty());
        assert!(ev.skill_not_invoked);
        // Not a read: only the errored grep is.
        let paths: Vec<&str> = ev.outside_reads.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["~/.gitconfig"]);
        // Not a script error.
        assert!(ev.script_errors.is_empty());
        // Not a use of an allow rule.
        assert_eq!(ev.unused_allow_rules, ["Skill", "Read"]);
        assert_eq!(ev.allow_rules_only_denied, ["Skill", "Read"]);
        let notes = ev.notes(false);
        assert!(notes.iter().any(|n| n == "allow rule matched only denied calls: Skill"), "{notes:?}");
        // Each is a denial, and a denied Skill shows its skill as the target.
        assert_eq!(ev.denials.len(), 4);
        assert_eq!(ev.denials[0].target, "planner");
    }

    #[test]
    fn denial_attribution_scores_subcommand_and_flags() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("skills/tasks");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::create_dir_all(root.join("references")).unwrap();
        std::fs::write(
            root.join("SKILL.md"),
            "# Tasks\n\n```bash\npython3 scripts/x.py list\npython3 scripts/x.py add --at 9am \"title\"\n```\n",
        )
        .unwrap();
        std::fs::write(root.join("references/hooks.md"), "```\n/abs/path/tasks/scripts/x.py check\n```\n").unwrap();
        std::fs::write(root.join("scripts/x.py"), "").unwrap();
        let skills = [InstalledSkill { name: "tasks".into(), source: root }];
        let read = |rel: &str| call("Read", json!({ "file_path": format!("/ws/.claude/skills/tasks/{rel}") }), Some(ToolOutcome::Success), rel);
        let prescribed = |cmd: &str| {
            let calls = [read("SKILL.md"), read("references/hooks.md"), call("Bash", json!({ "command": cmd }), Some(ToolOutcome::Denied), "t")];
            analyze(EvidenceInput { calls: &calls, skills: &skills, ..Default::default() }).denials[0].prescribed.clone()
        };

        let p = prescribed("python3 .claude/skills/tasks/scripts/x.py add --at 10am 'call bob'").unwrap();
        assert_eq!((p.file.as_str(), p.line), ("SKILL.md", 5));
        assert_eq!(p.basis, ["script", "subcommand `add`", "`--at`", "same shape"]);
        let p = prescribed("python3 .claude/skills/tasks/scripts/x.py list").unwrap();
        assert_eq!((p.file.as_str(), p.line), ("SKILL.md", 4));
        let p = prescribed("python3 scripts/x.py check").unwrap();
        assert_eq!((p.file.as_str(), p.line), ("references/hooks.md", 2));
        // A subcommand no doc line shares: no prescribing line.
        assert_eq!(prescribed("python3 scripts/x.py audit"), None);
        // No subcommand: SKILL.md:4 and hooks.md:2 tie (same shape, no extra flag): no line,
        // never the first one (profile counts the same call as a tie); the note names both.
        assert_eq!(prescribed("python3 scripts/x.py --help"), None);
        let calls = [read("SKILL.md"), read("references/hooks.md"), call("Bash", json!({"command": "python3 scripts/x.py --help"}), Some(ToolOutcome::Denied), "t")];
        let ev = analyze(EvidenceInput { calls: &calls, skills: &skills, ..Default::default() });
        assert_eq!(ev.denials[0].tied, ["SKILL.md:4", "references/hooks.md:2"]);
        assert!(ev.notes(false)[1].contains("no single line: SKILL.md:4, references/hooks.md:2 match equally"), "{:?}", ev.notes(false));

        let calls = [read("SKILL.md"), call("Bash", json!({"command": "python3 scripts/x.py add --at 1"}), Some(ToolOutcome::Denied), "t")];
        let notes = analyze(EvidenceInput { calls: &calls, skills: &skills, ..Default::default() }).notes(false);
        assert!(notes[1].contains("matched by script + subcommand `add` + `--at` + same shape"), "{notes:?}");

        assert_eq!(subcommand_after("\"$D\"/scripts/x.py add --at", "scripts/x.py").as_deref(), Some("add"));
        assert_eq!(subcommand_after("scripts/x.py --at 1", "scripts/x.py"), None);
        assert_eq!(subcommand_after("scripts/x.py input.json", "scripts/x.py"), None);
        assert_eq!(subcommand_after("scripts/x.py | jq", "scripts/x.py"), None);
        assert_eq!(subcommand_after("scripts/x.py", "scripts/x.py"), None);
    }

    #[test]
    fn rule_matching() {
        let bash = |c: &str| call("Bash", json!({"command": c}), None, "x");
        assert!(rule_matches("Bash(npm test:*)", &bash("cd a && npm test -- -x"), None));
        assert!(!rule_matches("Bash(npm test:*)", &bash("npm run build"), None));
        assert!(rule_matches("Bash(git *)", &bash("git status"), None));
        assert!(rule_matches("Bash", &bash("anything"), None));
        assert!(rule_matches("mcp__gh", &call("mcp__gh__issue", json!({}), None, "x"), None));
        assert!(!rule_matches("mcp__gh", &call("mcp__ghx__issue", json!({}), None, "x"), None));
        let w = Path::new("/w");
        assert!(rule_matches("Edit(src/**)", &call("Edit", json!({"file_path": "/w/src/a/b.rs"}), None, "x"), Some(w)));
        assert!(!rule_matches("Edit(src/**)", &call("Edit", json!({"file_path": "/w/lib/b.rs"}), None, "x"), Some(w)));
        assert!(wildcard("a*b*c", "a--b--c") && !wildcard("a*b", "a--c"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn installed_skills_from_context() {
        let d = tempfile::tempdir().unwrap();
        let s = skill_dir(d.path());
        let t = d.path().join("tests/x");
        std::fs::create_dir_all(t.join("fixture/.claude/skills/other")).unwrap();
        std::fs::write(t.join("fixture/.claude/skills/other/SKILL.md"), "---\nname: other-name\n---\n").unwrap();
        let topts = crate::yaml::TestOptions::from_yaml(
            "fixture: fixture\ncontext:\n  - { path: .claude/skills/planner, from: ../../skills/planner }\n  - .claude/skills/other\n  - CLAUDE.md\n",
        )
        .unwrap();
        let got = installed_skills(&topts, &t, Some(&t.join("fixture")));
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["planner", "other-name"]);
        assert_eq!(got[0].scripts(), ["scripts/plan.py"]);
        assert_eq!(got[0].source, s.source.canonicalize().unwrap());
    }
}
