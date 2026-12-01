//! `--from-logs`: draft a prompts file from the user's real prompts in their local Claude
//! Code session logs. No LLM involved, nothing leaves the machine.
//!
//! - **should**: the genuine user prompt of each turn in which the skill was invoked
//!   (`tool_use` `Skill` with `input.skill` = name or `plugin:name`).
//! - **should_not**: prompts from sessions where the skill was listed (`skill_listing`
//!   attachment) but not invoked in the turn that followed, ranked by word overlap with
//!   the skill's name and description (IDF-weighted cosine): the realistic near misses.
//!
//! Sessions whose `cwd` is a temp dir are skipped: they include aptitude's own trigger and
//! test runs, whose generated prompts must not be fed back in.

use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context};
use serde_json::Value;

use super::detect::skill_matches;
use super::prompts::{write_new, PromptsLocation, TriggerPrompts};
use super::skills::TriggerSkill;

/// Default cap on sessions read (newest first).
pub const DEFAULT_MAX_SESSIONS: usize = 500;
/// Default cap per prompt list.
pub const DEFAULT_MAX_PROMPTS: usize = 8;
/// Below this many should prompts, the skill has little real usage.
pub const FEW_SHOULD: usize = 3;

const MIN_WORDS: usize = 4;
const MAX_CHARS: usize = 600;
const TRUNCATE_CHARS: usize = 400;
const NEAR_DUP_JACCARD: f64 = 0.8;

/// One event of a session that mining cares about, in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A genuine user prompt, already cleaned.
    Prompt(String),
    /// A `Skill` tool call with this `input.skill`.
    SkillCall(String),
    /// A `skill_listing` attachment with these names.
    Listing(Vec<String>),
}

/// A parsed main session file.
#[derive(Debug, Clone, Default)]
pub struct Session {
    /// First `cwd` seen in the file.
    pub cwd: Option<String>,
    /// Mining events in order.
    pub events: Vec<Event>,
}

/// The sessions read from a projects directory.
#[derive(Debug, Clone, Default)]
pub struct Scan {
    /// Sessions read and kept.
    pub sessions: Vec<Session>,
    /// Sessions skipped because their cwd is a temp dir.
    pub excluded_temp: usize,
}

/// What mining found for one skill.
#[derive(Debug, Clone, Default)]
pub struct Mined {
    /// Skill invocations found.
    pub invocations: usize,
    /// Distinct should candidates (after cleaning and dedupe, before the cap).
    pub should_candidates: usize,
    /// Distinct near-miss candidates (after cleaning and dedupe, before the cap).
    pub should_not_candidates: usize,
    /// The capped prompts to write.
    pub prompts: TriggerPrompts,
}

/// Temp-dir prefixes whose sessions are excluded: the fixed ones plus `$TMPDIR` (as given
/// and canonicalized).
pub fn temp_prefixes() -> Vec<String> {
    let mut out: Vec<String> = ["/var/folders/", "/private/var/folders/", "/tmp/", "/private/tmp/"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(t) = std::env::var_os("TMPDIR") {
        let t = PathBuf::from(t);
        let mut add = |p: &Path| {
            let s = p.to_string_lossy();
            let s = if s.ends_with('/') { s.into_owned() } else { format!("{s}/") };
            if s.len() > 1 && !out.contains(&s) {
                out.push(s);
            }
        };
        add(&t);
        if let Ok(c) = t.canonicalize() {
            add(&c);
        }
    }
    out
}

/// Is `cwd` under one of the temp `prefixes`?
pub fn is_temp_cwd(cwd: &str, prefixes: &[String]) -> bool {
    let with_slash = format!("{}/", cwd.trim_end_matches('/'));
    prefixes.iter().any(|p| with_slash.starts_with(p.as_str()))
}

/// Claude's project-dir encoding of a path: every non-alphanumeric char becomes `-`.
fn encode_dir(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// `~/.claude/projects`.
pub fn default_projects_dir() -> anyhow::Result<PathBuf> {
    let home = dirs::home_dir().context("could not determine the home directory")?;
    Ok(home.join(".claude").join("projects"))
}

/// Read up to `max_sessions` main session files (`<projects>/*/*.jsonl`, never
/// `subagents/`), newest first, skipping temp-cwd sessions (which do not count toward the
/// cap).
pub fn scan(projects: &Path, max_sessions: usize, prefixes: &[String]) -> anyhow::Result<Scan> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(projects)
        .with_context(|| format!("no Claude Code session logs at {}", projects.display()))?;
    for dir in entries.flatten() {
        let Ok(inner) = std::fs::read_dir(dir.path()) else { continue };
        for f in inner.flatten() {
            let p = f.path();
            if p.extension().is_some_and(|e| e == "jsonl") && p.is_file() {
                let mtime = f.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                files.push((mtime, p));
            }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let temp_dirs: Vec<String> =
        prefixes.iter().map(|p| encode_dir(p.trim_end_matches('/')) + "-").collect();
    let mut out = Scan::default();
    for (_, path) in files {
        if out.sessions.len() >= max_sessions {
            break;
        }
        // Cheap pre-check on the project dir name, which encodes the cwd.
        let dir_name = path
            .parent()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if temp_dirs.iter().any(|t| dir_name.starts_with(t.as_str())) {
            out.excluded_temp += 1;
            continue;
        }
        let Ok(session) = read_session(&path) else { continue };
        if session.cwd.as_deref().is_some_and(|c| is_temp_cwd(c, prefixes)) {
            out.excluded_temp += 1;
            continue;
        }
        out.sessions.push(session);
    }
    Ok(out)
}

/// Parse one session file leniently: unreadable lines and unknown types are skipped.
pub fn read_session(path: &Path) -> std::io::Result<Session> {
    let file = std::fs::File::open(path)?;
    let mut s = Session::default();
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        parse_line(&v, &mut s);
    }
    Ok(s)
}

/// Parse a session from JSONL text (for tests).
pub fn parse_session_text(text: &str) -> Session {
    let mut s = Session::default();
    for line in text.lines() {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            parse_line(&v, &mut s);
        }
    }
    s
}

fn parse_line(v: &Value, s: &mut Session) {
    if s.cwd.is_none() {
        if let Some(c) = v.get("cwd").and_then(Value::as_str) {
            s.cwd = Some(c.to_string());
        }
    }
    if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return;
    }
    match v.get("type").and_then(Value::as_str) {
        Some("user") => {
            if let Some(p) = user_prompt(v) {
                s.events.push(Event::Prompt(p));
            }
        }
        Some("assistant") => {
            let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else {
                return;
            };
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && b.get("name").and_then(Value::as_str) == Some("Skill")
                {
                    if let Some(sk) = b.pointer("/input/skill").and_then(Value::as_str) {
                        s.events.push(Event::SkillCall(sk.to_string()));
                    }
                }
            }
        }
        Some("attachment") => {
            let Some(a) = v.get("attachment") else { return };
            if a.get("type").and_then(Value::as_str) == Some("skill_listing") {
                let names = a
                    .get("names")
                    .and_then(Value::as_array)
                    .map(|ns| ns.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                s.events.push(Event::Listing(names));
            }
        }
        _ => {}
    }
}

/// The cleaned text of a genuine user prompt line, or `None`.
fn user_prompt(v: &Value) -> Option<String> {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
    if flag("isMeta") || flag("isCompactSummary") || flag("isVisibleInTranscriptOnly") {
        return None;
    }
    if v.get("toolUseResult").is_some() || v.get("sourceToolUseID").is_some() {
        return None;
    }
    // `claude -p` runs are scripted (graders, harnesses), not the user's own phrasing.
    if v.get("entrypoint").and_then(Value::as_str) == Some("sdk-cli") {
        return None;
    }
    // Newer logs tag the origin; anything not typed by a human is out.
    if let Some(kind) = v.pointer("/origin/kind").and_then(Value::as_str) {
        if kind != "human" {
            return None;
        }
    }
    let content = v.pointer("/message/content")?;
    let raw = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("tool_result") => return None,
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                return None;
            }
            parts.join("\n")
        }
        _ => return None,
    };
    let trimmed = raw.trim_start();
    if trimmed.starts_with('<') || trimmed.starts_with("[Request interrupted") {
        return None;
    }
    clean(&strip_pasted(&raw))
}

/// Remove `<pasted_content …>…</pasted_content>` blocks (and unclosed openers).
fn strip_pasted(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<pasted_content") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(close_tag) = after.find('>') else { return out };
        if after[..close_tag].ends_with('/') {
            rest = &after[close_tag + 1..];
            continue;
        }
        match after.find("</pasted_content>") {
            Some(end) => rest = &after[end + "</pasted_content>".len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Trim, collapse whitespace, drop slash commands and prompts too short or long;
/// truncate long ones at a sentence boundary.
pub fn clean(text: &str) -> Option<String> {
    let s = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if is_slash_command(&s) {
        return None;
    }
    let s = if s.chars().count() > TRUNCATE_CHARS {
        if s.chars().count() > MAX_CHARS {
            truncate_at_sentence(&s, TRUNCATE_CHARS)?
        } else {
            truncate_at_sentence(&s, TRUNCATE_CHARS).unwrap_or(s)
        }
    } else {
        s
    };
    (s.split_whitespace().count() >= MIN_WORDS).then_some(s)
}

fn is_slash_command(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('/') else { return false };
    let first = rest.split_whitespace().next().unwrap_or("");
    !first.is_empty()
        && first.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == ':')
}

/// The longest prefix of at most `max` chars ending in `.`, `?` or `!` (followed by a
/// space or the end); `None` if there is none with enough words.
fn truncate_at_sentence(s: &str, max: usize) -> Option<String> {
    let byte_max = s.char_indices().nth(max).map(|(i, _)| i).unwrap_or(s.len());
    let head = &s[..byte_max];
    let bytes = s.as_bytes();
    let end = head
        .char_indices()
        .rev()
        .find(|&(i, c)| {
            matches!(c, '.' | '?' | '!') && (i + 1 == s.len() || bytes.get(i + 1) == Some(&b' '))
        })
        .map(|(i, _)| i + 1)?;
    let out = s[..end].trim().to_string();
    (out.split_whitespace().count() >= MIN_WORDS).then_some(out)
}

const STOPWORDS: &[&str] = &[
    "a", "about", "after", "all", "also", "an", "and", "any", "are", "as", "at", "be", "been",
    "but", "by", "can", "could", "do", "does", "for", "from", "get", "has", "have", "how", "i",
    "if", "in", "into", "is", "it", "its", "just", "let", "like", "me", "my", "need", "not", "of",
    "on", "one", "or", "our", "please", "should", "so", "some", "than", "that", "the", "their",
    "them", "then", "there", "these", "this", "to", "up", "us", "use", "used", "using", "want",
    "was", "we", "were", "what", "when", "where", "which", "who", "why", "will", "with", "would",
    "you", "your",
];

/// Lowercase word tokens (letters/digits), minus stopwords and 1-char words.
pub fn tokens(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1 && !STOPWORDS.contains(w))
        .map(str::to_string)
        .collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

/// IDF-weighted cosine between a prompt's words and the skill's words (binary term
/// frequencies). `idf` gives a word's weight; words it lacks get `default_idf`.
pub fn similarity(
    prompt: &HashSet<String>,
    skill: &HashSet<String>,
    idf: &HashMap<String, f64>,
    default_idf: f64,
) -> f64 {
    let w = |t: &String| idf.get(t).copied().unwrap_or(default_idf).powi(2);
    let norm = |s: &HashSet<String>| s.iter().map(w).sum::<f64>().sqrt();
    let (np, ns) = (norm(prompt), norm(skill));
    if np == 0.0 || ns == 0.0 {
        return 0.0;
    }
    prompt.intersection(skill).map(w).sum::<f64>() / (np * ns)
}

/// Smoothed IDF of each word over `docs`, and the IDF of an unseen word.
fn idf_table(docs: &[HashSet<String>]) -> (HashMap<String, f64>, f64) {
    let n = docs.len() as f64;
    let mut df: HashMap<String, usize> = HashMap::new();
    for d in docs {
        for t in d {
            *df.entry(t.clone()).or_default() += 1;
        }
    }
    let idf = |df: f64| ((n + 1.0) / (df + 1.0)).ln() + 1.0;
    (df.into_iter().map(|(t, c)| (t, idf(c as f64))).collect(), idf(0.0))
}

/// Order-preserving dedupe: case-insensitive exact, then near-duplicates (word Jaccard
/// ≥ 0.8) of anything kept already or in `against`.
fn dedupe(items: Vec<String>, against: &[String]) -> Vec<String> {
    let against_tokens: Vec<HashSet<String>> = against.iter().map(|s| word_set(s)).collect();
    let against_lower: HashSet<String> = against.iter().map(|s| s.to_lowercase()).collect();
    let mut seen_lower = HashSet::new();
    let mut kept: Vec<(String, HashSet<String>)> = Vec::new();
    for it in items {
        let lower = it.to_lowercase();
        if against_lower.contains(&lower) || !seen_lower.insert(lower) {
            continue;
        }
        let t = word_set(&it);
        if kept.iter().map(|(_, k)| k).chain(against_tokens.iter()).any(|k| jaccard(&t, k) >= NEAR_DUP_JACCARD) {
            continue;
        }
        kept.push((it, t));
    }
    kept.into_iter().map(|(s, _)| s).collect()
}

/// All lowercase words (stopwords kept): the near-duplicate test should see the whole text.
fn word_set(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Mine should / near-miss prompts for `skill` from scanned sessions (newest first).
pub fn mine(sessions: &[Session], skill: &TriggerSkill, max_prompts: usize) -> Mined {
    let name = skill.name.as_str();
    let mut invocations = 0;
    let mut should = Vec::new();
    let mut near = Vec::new();
    for s in sessions {
        let listed = s.events.iter().any(|e| match e {
            Event::Listing(ns) => ns.iter().any(|n| skill_matches(n, name)),
            _ => false,
        });
        // Turns: a prompt and everything up to the next prompt.
        let mut current: Option<&String> = None;
        let mut invoked = false;
        let mut turns: Vec<(&String, bool)> = Vec::new();
        for e in &s.events {
            match e {
                Event::Prompt(p) => {
                    if let Some(c) = current.take() {
                        turns.push((c, invoked));
                    }
                    current = Some(p);
                    invoked = false;
                }
                Event::SkillCall(sk) if skill_matches(sk, name) => {
                    invocations += 1;
                    invoked = true;
                }
                _ => {}
            }
        }
        if let Some(c) = current {
            turns.push((c, invoked));
        }
        // Newest turns first within a session too.
        for (p, inv) in turns.into_iter().rev() {
            if inv {
                should.push(p.clone());
            } else if listed {
                near.push(p.clone());
            }
        }
    }

    let should = dedupe(should, &[]);
    let near = dedupe(near, &should);
    let skill_tokens = tokens(&format!("{} {}", name.replace('-', " "), skill.description));
    let near_tokens: Vec<HashSet<String>> = near.iter().map(|p| tokens(p)).collect();
    let (idf, default_idf) = idf_table(&near_tokens);
    let mut ranked: Vec<(f64, usize, String)> = near
        .into_iter()
        .zip(near_tokens)
        .enumerate()
        .filter_map(|(i, (p, t))| {
            let score = similarity(&t, &skill_tokens, &idf, default_idf);
            (score > 0.0).then_some((score, i, p))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));

    Mined {
        invocations,
        should_candidates: should.len(),
        should_not_candidates: ranked.len(),
        prompts: TriggerPrompts {
            should: should.into_iter().take(max_prompts).collect(),
            should_not: ranked.into_iter().take(max_prompts).map(|(_, _, p)| p).collect(),
        },
    }
}

/// Today's date (UTC) as `YYYY-MM-DD`.
pub fn today() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The prompts file text with the mined header.
pub fn render_mined_file(p: &TriggerPrompts, sessions: usize, date: &str) -> anyhow::Result<String> {
    Ok(format!(
        "# Mined by aptitude trigger --from-logs from {sessions} local sessions ({date}). Real \
         prompts from your own logs — review and edit; you own these.\n{}",
        serde_yaml::to_string(p)?
    ))
}

/// Write the mined prompts file for `skill` to `loc`; never overwrites (a file at the
/// configured or the deprecated in-skill location). Returns the path.
pub fn write_mined(
    skill: &TriggerSkill,
    p: &TriggerPrompts,
    sessions: usize,
    loc: &PromptsLocation,
) -> anyhow::Result<PathBuf> {
    let path = loc.path(skill);
    if let Some(existing) = loc.existing(skill) {
        bail!(
            "{} already exists; aptitude never overwrites it. Edit it, or delete it and run \
             --from-logs again.",
            existing.display()
        );
    }
    write_new(&path, &render_mined_file(p, sessions, &today())?)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/mine").join(name)
    }

    fn skill(name: &str, desc: &str, dir: PathBuf) -> TriggerSkill {
        TriggerSkill {
            name: name.into(),
            dir,
            skill_md: PathBuf::new(),
            description: desc.into(),
            description_line: 0,
            body: String::new(),
        }
    }

    fn prefixes() -> Vec<String> {
        ["/var/folders/", "/private/var/folders/", "/tmp/", "/private/tmp/"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    const DESC: &str = "Read league schedules, game results and standings for a sports account.";

    #[test]
    fn extracts_should_bare_and_plugin_qualified() {
        let s = read_session(&fixture("projects/-w-alpha/s1.jsonl")).unwrap();
        let m = mine(&[s], &skill("league-tracker", DESC, PathBuf::new()), 8);
        assert_eq!(m.invocations, 2);
        assert_eq!(
            m.prompts.should,
            vec![
                "what time is my game on thursday night",
                "pull the league schedule for this week please",
            ]
        );
    }

    #[test]
    fn skips_wrappers_meta_tool_results_and_slash_commands() {
        let s = read_session(&fixture("projects/-w-alpha/s1.jsonl")).unwrap();
        let prompts: Vec<&str> = s
            .events
            .iter()
            .filter_map(|e| match e {
                Event::Prompt(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        for p in &prompts {
            assert!(!p.starts_with('<') && !p.starts_with('/'), "{p}");
            assert!(!p.contains("SKILL body") && !p.contains("tool output"), "{p}");
            assert!(!p.contains("secret paste"), "{p}");
            assert!(!p.contains("sidechain"), "{p}");
            assert!(!p.contains("grader") && !p.contains("automated"), "{p}");
        }
        assert!(prompts.contains(&"pull the league schedule for this week please"));
        // Pasted content stripped, the rest kept.
        assert!(prompts.contains(&"summarize this log file for me"), "{prompts:?}");
    }

    #[test]
    fn excludes_temp_cwd_sessions() {
        let projects = fixture("projects");
        let scan = scan(&projects, 500, &prefixes()).unwrap();
        // -private-tmp-aptv0 is excluded by dir name, -w-tempcwd by its cwd field.
        assert_eq!(scan.excluded_temp, 2);
        assert_eq!(scan.sessions.len(), 2);
        assert!(scan.sessions.iter().all(|s| !is_temp_cwd(s.cwd.as_deref().unwrap(), &prefixes())));
        assert!(is_temp_cwd("/private/var/folders/ab/T/x", &prefixes()));
        assert!(!is_temp_cwd("/Users/u/tmpwork", &prefixes()));
        let capped = super::scan(&projects, 1, &prefixes()).unwrap();
        assert_eq!(capped.sessions.len(), 1);
    }

    #[test]
    fn near_misses_ranked_and_exclude_invoked_turns() {
        let projects = fixture("projects");
        let scan = scan(&projects, 500, &prefixes()).unwrap();
        let m = mine(&scan.sessions, &skill("league-tracker", DESC, PathBuf::new()), 8);
        let sn = &m.prompts.should_not;
        // Most similar first; a prompt with no shared words is not a near miss.
        assert_eq!(sn[0], "what are the standings in the premier league table");
        assert!(sn.contains(&"refactor the game loop in the engine".to_string()), "{sn:?}");
        assert!(!sn.iter().any(|p| p.contains("bake")), "{sn:?}");
        // Prompts that triggered the skill are never near misses.
        assert!(!sn.iter().any(|p| m.prompts.should.contains(p)));
        // Session beta never listed the skill: its prompts are not candidates.
        assert!(!sn.iter().any(|p| p.contains("beta")), "{sn:?}");
    }

    #[test]
    fn dedupes_exact_and_near_duplicates() {
        let items = vec![
            "Pull the league schedule for this week".to_string(),
            "pull the league schedule for this week".to_string(),
            "pull the league schedule for this week!".to_string(),
            "pull the league schedule for this week now".to_string(),
            "something different entirely here".to_string(),
        ];
        let d = dedupe(items, &[]);
        assert_eq!(
            d,
            vec!["Pull the league schedule for this week", "something different entirely here"]
        );
        let d = dedupe(vec!["something different entirely here".into()], &d);
        assert!(d.is_empty());
    }

    #[test]
    fn caps_prompt_lists() {
        let events: Vec<Event> = (0..20)
            .flat_map(|i| {
                [
                    Event::Prompt(format!("league schedule question number {i} unique{i}")),
                    Event::SkillCall("league-tracker".into()),
                ]
            })
            .collect();
        let s = Session { cwd: None, events };
        let m = mine(&[s], &skill("league-tracker", DESC, PathBuf::new()), 3);
        assert_eq!(m.should_candidates, 20);
        assert_eq!(m.prompts.should.len(), 3);
        // Newest first.
        assert!(m.prompts.should[0].contains("number 19"));
    }

    #[test]
    fn cleans_text() {
        assert_eq!(clean("  a  b\n c   d ").as_deref(), Some("a b c d"));
        assert_eq!(clean("too short here"), None);
        assert_eq!(clean("/review-pr 12 now please"), None);
        assert!(clean("/Users/u/x.rs has a bug in it").is_some());
        let long = format!("{} Then do the rest. {}", "word ".repeat(70), "more ".repeat(100));
        let c = clean(&long).unwrap();
        assert!(c.ends_with("the rest.") && c.chars().count() <= TRUNCATE_CHARS, "{c}");
        assert_eq!(clean(&"word ".repeat(200)), None);
        assert_eq!(strip_pasted("a <pasted_content id=\"1\">x\ny</pasted_content> b"), "a  b");
    }

    #[test]
    fn refuses_overwrite_and_writes_header() {
        let dir = tempfile::tempdir().unwrap();
        let sk = skill("league-tracker", DESC, dir.path().join("skills/league-tracker"));
        let p = TriggerPrompts { should: vec!["a b c d".into()], should_not: vec![] };
        let loc = PromptsLocation::new(dir.path(), "tests/{skill}/triggers.yaml");
        let path = write_mined(&sk, &p, 7, &loc).unwrap();
        assert_eq!(path, dir.path().join("tests/league-tracker/triggers.yaml"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Mined by aptitude trigger --from-logs from 7 local sessions ("));
        assert_eq!(super::super::prompts::parse_prompts(&text).unwrap(), p);
        let err = write_mined(&sk, &p, 7, &loc).unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        // A deprecated in-skill file also blocks writing.
        let legacy = super::super::prompts::legacy_prompts_path(&sk.dir);
        std::fs::create_dir_all(&sk.dir).unwrap();
        std::fs::write(&legacy, "should: [x]\n").unwrap();
        let other = PromptsLocation::new(dir.path(), "other/{skill}.yaml");
        let err = write_mined(&sk, &p, 7, &other).unwrap_err().to_string();
        assert!(err.contains("aptitude.triggers.yaml"), "{err}");
    }

    #[test]
    fn today_is_a_date() {
        let t = today();
        assert_eq!(t.len(), 10);
        assert_eq!(&t[4..5], "-");
    }
}
