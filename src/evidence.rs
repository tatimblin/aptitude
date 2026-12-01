//! Run evidence: facts about one agent run, read from its session log, that explain a
//! result the assertions alone do not.
//!
//! - `skill_not_invoked`: the test installs skills and none of them fired, so failing
//!   assertions may be a trigger problem rather than the skill's content.
//! - `script_errors`: a command running a file under an installed skill's `scripts/` ended
//!   in an error, even when every assertion passed.
//! - `denials`: denied tool calls with the reason Claude Code gave; when the command runs a
//!   skill script that the skill's own docs prescribe in a fenced block, the prescribing
//!   line is named.
//! - `outside_reads`: Read / Grep / Glob / Bash reads of paths outside the workspace.
//! - `unused_allow_rules`: `allowed_tools` entries that matched no call in the run.
//!
//! These are facts (design doc §6.2), never pass/fail inputs. They are attached to the
//! [`TestReport`](crate::report::TestReport) and summarized into the run ledger.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::parser::{ToolCall, ToolOutcome};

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

    /// Lines inside fenced code blocks of `SKILL.md` and `references/**/*.md`:
    /// `(file relative to the skill, 1-based line, text)`.
    pub fn fenced_lines(&self) -> Vec<(String, usize, String)> {
        let mut docs = vec![self.source.join("SKILL.md")];
        let mut refs: Vec<PathBuf> = walkdir::WalkDir::new(self.source.join("references"))
            .follow_links(true)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "md"))
            .map(|e| e.into_path())
            .collect();
        refs.sort();
        docs.extend(refs);
        let mut out = Vec::new();
        for doc in docs {
            let Ok(text) = std::fs::read_to_string(&doc) else { continue };
            let rel = doc.strip_prefix(&self.source).unwrap_or(&doc).to_string_lossy().replace('\\', "/");
            let mut fence: Option<String> = None;
            for (i, line) in text.lines().enumerate() {
                let t = line.trim_start();
                let marker: String = t.chars().take_while(|c| *c == '`' || *c == '~').collect();
                if marker.len() >= 3 {
                    match &fence {
                        None => {
                            fence = Some(marker);
                            continue;
                        }
                        Some(open) if marker.starts_with(open.as_str()) && t.trim() == marker => {
                            fence = None;
                            continue;
                        }
                        _ => {}
                    }
                }
                if fence.is_some() {
                    out.push((rel.clone(), i + 1, line.trim().to_string()));
                }
            }
        }
        out
    }
}

/// The name a skill directory is invoked by: `name:` in its `SKILL.md`, else the dir name.
pub fn skill_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
    crate::trigger::skills::parse_frontmatter(&text)
        .name
        .filter(|n| !n.trim().is_empty())
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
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
        let dirs: Vec<PathBuf> = if ws == skills_dir {
            std::fs::read_dir(&source)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.join("SKILL.md").is_file())
                .collect()
        } else if ws.parent() == Some(skills_dir.as_path()) {
            vec![source]
        } else {
            continue;
        };
        for d in dirs {
            let Some(name) = skill_name(&d) else { continue };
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
    pub line: usize,
    /// The fenced line.
    pub text: String,
    /// Both use (or both avoid) shell variables / substitutions: the agent copied the form.
    pub same_shape: bool,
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
}

/// A read of a path outside the workspace.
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
    /// `skill` params of Skill tool calls, in order.
    pub skills_invoked: Vec<String>,
    /// The test installs skills and none of them was invoked.
    pub skill_not_invoked: bool,
    pub script_errors: Vec<ScriptError>,
    pub denials: Vec<Denial>,
    pub outside_reads: Vec<OutsideRead>,
    /// `allowed_tools` entries that matched no call.
    pub unused_allow_rules: Vec<String>,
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
            out.insert(id.to_string(), (text, code.clone()));
        }
    }
    out
}

fn str_param<'a>(call: &'a ToolCall, key: &str) -> Option<&'a str> {
    call.params.get(key).and_then(Value::as_str)
}

/// The command or path a call targets, for display.
fn target_of(call: &ToolCall) -> String {
    ["command", "file_path", "notebook_path", "path", "url", "pattern"]
        .iter()
        .find_map(|k| str_param(call, k))
        .unwrap_or("")
        .to_string()
}

/// Whether `text` mentions `script` (`scripts/x.py`) as a whole path segment.
pub(crate) fn mentions_script(text: &str, script: &str) -> bool {
    mentions(text, script, true)
}

/// Whether `text` contains `name` not glued to a longer name. With `strict`, a following
/// `.` also counts as glued (`x.py.bak`); without, it does not (a regex `x.py.*`).
pub(crate) fn mentions(text: &str, script: &str, strict: bool) -> bool {
    let mut from = 0;
    while let Some(i) = text[from..].find(script) {
        let start = from + i;
        let end = start + script.len();
        let before_ok = start == 0 || !text[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-');
        let after_ok =
            !text[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-' || (strict && c == '.'));
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Uses a shell variable, assignment prefix or command substitution.
fn uses_shell_vars(cmd: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\$\{?[A-Za-z_]|\$\(|`|(^|[\s;&])[A-Z_][A-Z0-9_]*=").unwrap())
        .is_match(cmd)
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

/// Simple wildcard match: `*` matches any run of characters (including `/` and spaces).
fn wildcard(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// Approximates Claude Code's permission-rule matching: `Tool` matches the tool name (an
/// `mcp__server` rule matches its tools); `Bash(prefix:*)` is a prefix of the command or
/// of one of its `&&` / `||` / `;` / `|` parts; other `Tool(spec)` specs are `*` wildcards
/// over the command, path (absolute or workspace-relative) or URL.
pub fn rule_matches(rule: &str, call: &ToolCall, workdir: Option<&Path>) -> bool {
    let rule = rule.trim();
    let (name, spec) = match rule.find('(') {
        Some(i) if rule.ends_with(')') => (&rule[..i], Some(&rule[i + 1..rule.len() - 1])),
        _ => (rule, None),
    };
    let name_ok = call.name == name
        || (name.starts_with("mcp__") && name.matches("__").count() == 1 && call.name.starts_with(&format!("{name}__")))
        || (name == "Agent" && call.name == "Task")
        || (name == "Task" && call.name == "Agent");
    if !name_ok {
        return false;
    }
    let Some(spec) = spec.filter(|s| !s.is_empty() && *s != "*") else { return true };
    if call.name == "Bash" {
        let Some(cmd) = str_param(call, "command") else { return false };
        let mut parts = vec![cmd.trim().to_string()];
        let re = regex::Regex::new(r"&&|\|\||;|\||\n").unwrap();
        parts.extend(re.split(cmd).map(|p| p.trim().to_string()).filter(|p| !p.is_empty()));
        return parts.iter().any(|p| match spec.strip_suffix(":*") {
            Some(prefix) => p.starts_with(prefix),
            None => wildcard(spec, p),
        });
    }
    if let Some(domain) = spec.strip_prefix("domain:") {
        return str_param(call, "url").is_some_and(|u| u.contains(domain));
    }
    let target = target_of(call);
    if target.is_empty() {
        return true;
    }
    let spec = spec.replace("**", "*");
    let spec = spec.strip_prefix("//").map(|s| format!("/{s}")).unwrap_or(spec);
    let spec = spec.strip_prefix("./").unwrap_or(&spec).to_string();
    let rel = workdir.and_then(|w| crate::paths::relativize(&target, w));
    wildcard(&spec, &target) || rel.is_some_and(|r| wildcard(&spec, &r))
}

/// Compute the evidence of one run.
pub fn analyze(input: EvidenceInput<'_>) -> Evidence {
    let facts = input.session_log.map(read_log_facts).unwrap_or_default();
    let home = home_dir();
    let skill_scripts: Vec<(&InstalledSkill, Vec<String>)> = input.skills.iter().map(|s| (s, s.scripts())).collect();
    let mut fenced_cache: BTreeMap<String, Vec<(String, usize, String)>> = BTreeMap::new();

    let mut ev = Evidence {
        skills_installed: input.skills.iter().map(|s| s.name.clone()).collect(),
        tokens: facts.tokens,
        ..Default::default()
    };
    for call in input.calls {
        if call.name == "Skill" {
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
                let mut prescribed = None;
                if let Some(cmd) = cmd {
                    for (skill, script) in scripts_in(cmd, &skill_scripts) {
                        let Some(s) = input.skills.iter().find(|s| s.name == skill) else { continue };
                        let lines = fenced_cache.entry(skill.clone()).or_insert_with(|| s.fenced_lines());
                        let shape = uses_shell_vars(cmd);
                        let mut cands = lines.iter().filter(|(_, _, t)| mentions_script(t, &script));
                        let all: Vec<_> = cands.by_ref().collect();
                        let pick = all
                            .iter()
                            .find(|(_, _, t)| uses_shell_vars(t) == shape)
                            .or_else(|| all.first());
                        if let Some((file, line, text)) = pick {
                            prescribed = Some(Prescribed {
                                skill: skill.clone(),
                                file: file.clone(),
                                line: *line,
                                text: text.clone(),
                                same_shape: uses_shell_vars(text) == shape,
                            });
                            break;
                        }
                    }
                }
                ev.denials.push(Denial { tool: call.name.clone(), target, reason, reason_code, prescribed });
            }
            _ => {}
        }
        if let Some(w) = input.workdir {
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
    ev.unused_allow_rules = input
        .allowed_tools
        .iter()
        .filter(|r| !input.calls.iter().any(|c| rule_matches(r, c, input.workdir)))
        .cloned()
        .collect();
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
            match &d.prescribed {
                Some(p) if p.same_shape => {
                    line.push_str(&format!(" — the form {}:{} prescribes ({})", p.file, p.line, p.skill))
                }
                Some(p) => line.push_str(&format!(
                    " — {}:{} ({}) prescribes `{}`",
                    p.file,
                    p.line,
                    p.skill,
                    short(&p.text, 80)
                )),
                None => {}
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
            out.push(format!("allow rule matched no call: {r}"));
        }
        out
    }
}

/// Where and as what a run is recorded in the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerTarget {
    /// Project root (`<root>/.aptitude/runs.jsonl`).
    pub root: PathBuf,
    /// `run`, `check`, `trigger`.
    pub source: String,
}

/// Append `record`; on failure return a warning instead of failing the run.
pub fn append_record(root: &Path, record: &crate::ledger::RunRecord) -> Option<String> {
    crate::ledger::append(root, record)
        .err()
        .map(|e| format!("could not write the run ledger {}: {e:#}", crate::ledger::path(root).display()))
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

/// FNV-1a (32-bit) over `labels` and the contents of `paths` (files, or every file under a
/// directory in path order; symlinks followed), as 8 hex digits.
pub fn content_hash(labels: &[&str], paths: &[&Path]) -> String {
    let mut h: u32 = 0x811c_9dc5;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0193);
    };
    for l in labels {
        feed(l.as_bytes());
    }
    for p in paths {
        let mut files: Vec<PathBuf> = if p.is_dir() {
            walkdir::WalkDir::new(p)
                .follow_links(true)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect()
        } else {
            vec![p.to_path_buf()]
        };
        files.sort();
        for f in files {
            feed(f.strip_prefix(p).unwrap_or(&f).to_string_lossy().as_bytes());
            feed(&std::fs::read(&f).unwrap_or_default());
        }
    }
    format!("{h:08x}")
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
        let calls = vec![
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

        // Invoked via the Skill tool: no note.
        let mut calls = calls;
        calls.push(call("Skill", json!({"skill": "planner"}), Some(ToolOutcome::Success), "t4"));
        let ev = analyze(EvidenceInput { calls: &calls, skills: &skills, ..Default::default() });
        assert!(!ev.skill_not_invoked);
        assert_eq!(ev.skills_invoked, ["planner"]);

        // A plain-form denial picks the plain-form doc line.
        let plain = [call("Bash", json!({"command": "python3 scripts/plan.py"}), Some(ToolOutcome::Denied), "t9")];
        let ev = analyze(EvidenceInput { calls: &plain, skills: &skills, ..Default::default() });
        let p = ev.denials[0].prescribed.as_ref().unwrap();
        assert_eq!((p.file.as_str(), p.line), ("references/more.md", 2));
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

    #[test]
    fn ledger_errors_become_warnings() {
        let d = tempfile::tempdir().unwrap();
        // `.aptitude` is a file, so the ledger directory cannot be created.
        std::fs::write(d.path().join(".aptitude"), "").unwrap();
        let rec = crate::ledger::RunRecord {
            v: crate::ledger::VERSION,
            ts: now_secs(),
            source: "run".into(),
            test_path: "t.yaml".into(),
            test_name: "t".into(),
            arm: crate::ledger::Arm::AsIs,
            steering_hash: "00000000".into(),
            model: None,
            session_log: None,
            passed: true,
            assertions: vec![],
            skill_invoked: None,
            skills_invoked: vec![],
            tokens: None,
        };
        let w = append_record(d.path(), &rec).unwrap();
        assert!(w.contains("could not write the run ledger"), "{w}");
        let ok = tempfile::tempdir().unwrap();
        assert!(append_record(ok.path(), &rec).is_none());
        assert_eq!(crate::ledger::read(ok.path()).len(), 1);
    }

    #[test]
    fn content_hash_changes_with_content() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), "1").unwrap();
        let a = content_hash(&["x"], &[d.path()]);
        assert_eq!(a.len(), 8);
        assert_eq!(a, content_hash(&["x"], &[d.path()]));
        assert_ne!(a, content_hash(&["y"], &[d.path()]));
        std::fs::write(d.path().join("f"), "2").unwrap();
        assert_ne!(a, content_hash(&["x"], &[d.path()]));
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
