//! Which steering line prescribed a shell command: one answer, shared by run evidence
//! ([`crate::evidence`], a denied call in one run) and `profile` ([`crate::profile`], every
//! call of every session).
//!
//! - [`parts`]: a command as the simple commands it runs ([`Script::parts`]: heredoc bodies
//!   dropped; `;`, `&&`, `||`, `|`, `&`, newlines split outside quotes; subshells,
//!   `{ ...; }` groups, `$(...)` and backticks opened up).
//! - [`prescribe`]: each part against the lines of some docs. A part that mentions a known
//!   script matches the lines mentioning it (shell command lines first, then inline code
//!   spans, then the rest), scored by [`prescription_score`] then fewer flags the line has
//!   and the part lacks; a subcommand no candidate shares matches nothing. Any other part
//!   matches shell command lines and multi-word inline code spans that run the same command
//!   word and subcommand, scored by shared flags. Each part lands on its unique best line;
//!   a tie lands nowhere (facts only, never a guess).
//! - [`Prescription::lines`]: the call's lines, one per part that landed, in part order. A
//!   compound call is attributed per part but is ONE call: its first line is primary, the
//!   rest are "also" lines; counts count the call once, on the primary line.

use std::collections::HashSet;

use super::{unique_best, Line, Match};
use crate::command::{basename, Script, Simple};
use crate::steering::markdown::LineIndex;
use crate::steering::shell;

/// Shell builtins that never identify a prescribing line.
const TRIVIAL: &[&str] = &["cd", "echo", "printf", "export", "set", "true", "false", "sleep", "test", "[", "exit", "source", "."];

/// The parts of a command: its simple commands in order ([`Script::parts`]: heredoc bodies
/// dropped, `\` continuations joined, subshells and `{ ...; }` groups opened, and the
/// commands inside `$(...)` and backticks after the part holding them).
pub fn parts(cmd: &str) -> Vec<String> {
    Script::parse(cmd).parts.into_iter().map(|p| p.text).collect()
}

/// Whether `text` mentions `script` (`scripts/x.py`) as a whole path segment.
pub fn mentions_script(text: &str, script: &str) -> bool {
    mentions(text, script, true)
}

/// Whether `text` contains `name` not glued to a longer name. With `strict`, a following
/// `.` also counts as glued (`x.py.bak`); without, it does not (a regex `x.py.*`).
pub fn mentions(text: &str, script: &str, strict: bool) -> bool {
    mention_end(text, script, strict).is_some()
}

/// The end (byte index) of the first mention of `script` in `text` per [`mentions`].
fn mention_end(text: &str, script: &str, strict: bool) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = text[from..].find(script) {
        let start = from + i;
        let end = start + script.len();
        let before_ok = start == 0 || !text[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-');
        let after_ok =
            !text[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-' || (strict && c == '.'));
        if before_ok && after_ok {
            return Some(end);
        }
        from = start + 1;
    }
    None
}

/// The subcommand right after `script` in `text`: the next word when it is a plain name
/// (`x.py add --at 3` gives `add`). None when a flag, path, variable, shell operator or
/// nothing follows.
pub fn subcommand_after(text: &str, script: &str) -> Option<String> {
    let end = mention_end(text, script, true)?;
    let rest = text[end..].trim_start_matches(['"', '\'', '`']);
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let word = rest.split_whitespace().next()?;
    let word = word.trim_end_matches([';', ')']);
    let mut chars = word.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then(|| word.to_string())
}

/// The `--flag` names after `script` in `text` (values after `=` dropped).
pub fn flags_after(text: &str, script: &str) -> HashSet<String> {
    let Some(end) = mention_end(text, script, true) else { return HashSet::new() };
    text[end..]
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'']))
        .filter(|w| w.len() > 2 && w.starts_with("--") && w[2..].starts_with(|c: char| c.is_ascii_alphanumeric()))
        .map(|w| w.split('=').next().unwrap_or(w).to_string())
        .collect()
}

/// How well doc line `line` (which mentions `script`) prescribes `cmd` running `script`:
/// an equal subcommand scores 4, each shared `--flag` 1, the same shape (shell variables or
/// not) 1. Returns the score and its basis (`script`, ``subcommand `add` ``, `` `--at` ``,
/// `same shape`).
pub fn prescription_score(cmd: &str, script: &str, line: &str) -> (u32, Vec<String>) {
    let mut basis = vec!["script".to_string()];
    let mut score = 0;
    if let Some(s) = subcommand_after(cmd, script).filter(|s| subcommand_after(line, script).as_ref() == Some(s)) {
        score += 4;
        basis.push(format!("subcommand `{s}`"));
    }
    let flags = flags_after(cmd, script);
    let theirs = flags_after(line, script);
    let mut shared: Vec<&String> = flags.intersection(&theirs).collect();
    shared.sort();
    for f in shared {
        score += 1;
        basis.push(format!("`{f}`"));
    }
    if shell::uses_shell_vars(line) == shell::uses_shell_vars(cmd) {
        score += 1;
        basis.push("same shape".to_string());
    }
    (score, basis)
}

/// Inline code spans of a markdown line (text between backtick pairs).
pub fn code_spans(line: &str) -> Vec<&str> {
    line.split('`').skip(1).step_by(2).collect()
}

/// How much line `l` (0-based) of `doc` reads as a command for `needle`: 2 on a shell
/// command line, 1 when `needle` sits in an inline code span outside fences, else 0 (prose,
/// other fences, heredoc bodies).
fn code_tier(doc: &LineIndex, l: usize, needle: &str) -> u8 {
    if doc.is_shell(l) {
        2
    } else if !doc.is_code(l) && code_spans(&doc.lines[l]).iter().any(|s| mentions_script(s, needle)) {
        1
    } else {
        0
    }
}

/// `(command word, subcommand, --flags)` of one simple command.
fn parse_simple(simple: &Simple) -> Option<(String, Option<String>, Vec<String>)> {
    let words: Vec<&str> = simple
        .all_words()
        .map(|w| w.text.as_str())
        .skip_while(|w| *w == "$" || (w.contains('=') && !w.starts_with('-')) || *w == "sudo" || *w == "env")
        .collect();
    let first = words.first()?;
    let word = basename(first).to_string();
    if word.is_empty() || TRIVIAL.contains(&word.as_str()) || !word.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    let sub = words.get(1).filter(|w| {
        let mut ch = w.chars();
        ch.next().is_some_and(|c| c.is_ascii_alphabetic()) && ch.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':')
    });
    let flags = words
        .iter()
        .skip(1)
        .filter(|w| w.len() > 2 && w.starts_with("--"))
        .map(|w| w.split('=').next().unwrap_or(w).to_string())
        .collect();
    Some((word, sub.map(|s| s.to_string()), flags))
}

/// `(command word, subcommand, --flags)` of each simple command in doc text (heredoc
/// bodies are data, never commands).
fn doc_commands(text: &str) -> Vec<(String, Option<String>, Vec<String>)> {
    Script::parse(text).parts.iter().filter_map(parse_simple).collect()
}

/// The other candidate lines of a part, best first, without the line it landed on.
fn runners_up(cands: &[(u32, Line)], found: &Match<Line>) -> Vec<Line> {
    let Match::One(at) = *found else { return Vec::new() };
    let mut rest: Vec<&(u32, Line)> = cands.iter().filter(|c| c.1 != at).collect();
    rest.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    rest.into_iter().map(|c| c.1).collect()
}

/// One part that runs a known script, against the lines mentioning it; with the other lines
/// that run the same subcommand (or, for a part without one, mention the script).
fn script_match(docs: &[&LineIndex], part: &str, names: &[String]) -> (Match<Line>, Vec<Line>) {
    let mut cands: Vec<(u32, Line)> = Vec::new();
    let mut same_sub: Vec<Line> = Vec::new();
    for name in names {
        let mut found: Vec<(usize, usize)> = Vec::new();
        for (d, doc) in docs.iter().enumerate() {
            for (l, text) in doc.lines.iter().enumerate() {
                if mentions_script(text, name) {
                    found.push((d, l));
                }
            }
        }
        // Prescriptions first: shell command lines, then inline code, then the rest.
        let top = found.iter().map(|&(d, l)| code_tier(&docs[d], l, name)).max().unwrap_or(0);
        found.retain(|&(d, l)| code_tier(&docs[d], l, name) == top);
        let logical = |d: usize, l: usize| docs[d].logical[l].as_str();
        if let Some(sub) = subcommand_after(part, name) {
            if !found.iter().any(|&(d, l)| subcommand_after(logical(d, l), name).as_ref() == Some(&sub)) {
                continue;
            }
        }
        let ours = flags_after(part, name);
        let sub = subcommand_after(part, name);
        for (d, l) in found {
            if sub.is_none() || subcommand_after(logical(d, l), name) == sub {
                same_sub.push((d, l as u32 + 1));
            }
            // Tiebreak: fewer flags the line has and the command does not.
            let extra = flags_after(logical(d, l), name).difference(&ours).count().min(99) as u32;
            let score = prescription_score(part, name, logical(d, l)).0 * 100 + (99 - extra);
            let line = l as u32 + 1;
            match cands.iter_mut().find(|c| c.1 == (d, line)) {
                Some(c) => c.0 = c.0.max(score),
                None => cands.push((score, (d, line))),
            }
        }
    }
    let found = unique_best(cands.clone());
    let others = runners_up(&cands, &found).into_iter().filter(|x| same_sub.contains(x)).collect();
    (found, others)
}

/// One plain part against shell command lines and inline code spans: same command word and
/// subcommand, scored by shared flags; with the other lines that matched.
fn plain_match(docs: &[&LineIndex], (word, sub, flags): &(String, Option<String>, Vec<String>)) -> (Match<Line>, Vec<Line>) {
    let mut cands: Vec<(u32, Line)> = Vec::new();
    for (d, doc) in docs.iter().enumerate() {
        for (l, text) in doc.lines.iter().enumerate() {
            let segs: Vec<&str> = if doc.is_shell(l) {
                vec![doc.logical[l].as_str()]
            } else if doc.is_code(l) {
                Vec::new()
            } else {
                // A one-word span names a thing (`git`, `fixture`); a command has arguments.
                code_spans(text).into_iter().filter(|s| s.split_whitespace().nth(1).is_some()).collect()
            };
            let best = segs
                .iter()
                .flat_map(|seg| doc_commands(seg))
                .filter(|(w, s, _)| w == word && s == sub)
                // No subcommand: the flags must agree (`claude --version` is not `claude --print`).
                .filter(|(_, s, f)| s.is_some() || (f.is_empty() && flags.is_empty()) || f.iter().any(|x| flags.contains(x)))
                .map(|(_, s, f)| 2 + if s.is_some() { 4 } else { 0 } + f.iter().filter(|x| flags.contains(x)).count() as u32)
                .max();
            if let Some(score) = best {
                cands.push((score, (d, l as u32 + 1)));
            }
        }
    }
    let found = unique_best(cands.clone());
    let others = runners_up(&cands, &found);
    (found, others)
}

/// One part's match, with the basis of a script match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartMatch {
    /// The simple command.
    pub part: String,
    pub found: Match<Line>,
    /// For a part that runs a known script and landed: what the match rests on (see
    /// [`prescription_score`]); for a plain command, `command`.
    pub basis: Vec<String>,
    /// For a part that landed: the other lines it matched less well (same subcommand), best
    /// first. Shown so a reader can see what the line was chosen over.
    pub others: Vec<Line>,
}

/// Every part of a command against `docs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prescription {
    pub parts: Vec<PartMatch>,
}

impl Prescription {
    /// The call's lines, one per part that landed (deduplicated), in part order: the first
    /// is primary.
    pub fn lines(&self) -> Vec<Line> {
        let mut out = Vec::new();
        for p in &self.parts {
            if let Match::One(at) = p.found {
                if !out.contains(&at) {
                    out.push(at);
                }
            }
        }
        out
    }

    /// No part landed and at least one tied.
    pub fn tied(&self) -> bool {
        self.lines().is_empty() && self.parts.iter().any(|p| matches!(p.found, Match::Tie(_)))
    }

    /// The lines the first tied part tied between, when no part landed.
    pub fn tied_lines(&self) -> Vec<Line> {
        if !self.lines().is_empty() {
            return Vec::new();
        }
        self.parts
            .iter()
            .find_map(|p| match &p.found {
                Match::Tie(v) => Some(v.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The other lines the primary part matched less well ([`PartMatch::others`]).
    pub fn primary_others(&self) -> Vec<Line> {
        self.parts.iter().find(|p| matches!(p.found, Match::One(_))).map(|p| p.others.clone()).unwrap_or_default()
    }

    /// The basis of the part that landed on the primary line.
    pub fn primary_basis(&self) -> Vec<String> {
        self.parts.iter().find(|p| matches!(p.found, Match::One(_))).map(|p| p.basis.clone()).unwrap_or_default()
    }
}

/// Each part of `cmd` against the lines of `docs`. `scripts` are the script names
/// (`scripts/x.py`, a path with a `/`) the steering knows: a part mentioning one is matched
/// as a script command, any other as a plain command.
pub fn prescribe(docs: &[&LineIndex], cmd: &str, scripts: &[String]) -> Prescription {
    let mut out = Prescription::default();
    for simple in Script::parse(cmd).parts {
        let part = simple.text.clone();
        let names: Vec<String> = scripts.iter().filter(|n| mentions_script(&part, n)).cloned().collect();
        let (found, basis, others) = if !names.is_empty() {
            let (found, others) = script_match(docs, &part, &names);
            let basis = match &found {
                Match::One((d, l)) => names
                    .iter()
                    .filter(|n| mentions_script(&docs[*d].logical[*l as usize - 1], n))
                    .map(|n| prescription_score(&part, n, &docs[*d].logical[*l as usize - 1]))
                    .max_by_key(|(s, _)| *s)
                    .map(|(_, b)| b)
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            (found, basis, others)
        } else {
            match parse_simple(&simple) {
                Some(simple) => {
                    let (found, others) = plain_match(docs, &simple);
                    let basis = if matches!(found, Match::One(_)) { vec!["command".to_string()] } else { Vec::new() };
                    (found, basis, others)
                }
                None => continue,
            }
        };
        out.parts.push(PartMatch { part, found, basis, others });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribute::ask::{exhibited, predicted_ask};
    use crate::steering::shell::AskKind;

    fn doc(md: &str) -> LineIndex {
        LineIndex::markdown(md)
    }

    fn lines_of(p: &Prescription) -> Vec<u32> {
        p.lines().into_iter().map(|(_, l)| l).collect()
    }

    #[test]
    fn parts_split_compounds_and_open_substitutions() {
        assert_eq!(
            parts("A=/x; ls \"$A\" ; claude plugin details x 2>&1 | head -20; grep -q y f && echo ok"),
            ["A=/x", "ls \"$A\"", "claude plugin details x 2>&1", "head -20", "grep -q y f", "echo ok"]
        );
        assert_eq!(parts("D=$(mktemp -d) && (cd a && make)"), ["D=$(mktemp -d)", "mktemp -d", "cd a", "make"]);
        assert_eq!(parts("python3 x.py add \\\n  --at 1"), ["python3 x.py add    --at 1"]);
        assert_eq!(parts("cat > f <<'EOF'\nmake deploy\nEOF\nmake check"), ["cat > f <<'EOF'", "make check"]);
    }

    /// Shapes from a proof run: a skill that sets `SKILL_DIR` once, then runs plain and
    /// script commands; a call compounding the variable, a plain check and a grep.
    const SKILL: &str = "# S\n\n```bash\nSKILL_DIR=/absolute/path/to/s     # this skill's dir\n```\n\n```bash\nclaude plugin details s 2>&1\n```\n\n```bash\ngrep -A5 '\"Start\"' ~/.cfg 2>/dev/null | grep -q s \\\n  && echo yes || echo no\n```\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/r.py add \\\n  --cron \"1 2 3 4 *\" \\\n  --name P \\\n  --prompt \"p\"\n\npython3 \"$SKILL_DIR\"/scripts/r.py add \\\n  --at \"2027-06-11T08:57\" \\\n  --prompt \"q\"\n```\n";

    #[test]
    fn a_compound_call_lands_per_part_with_the_first_primary() {
        let d = doc(SKILL);
        let docs = [d.view()];
        let scripts = vec!["scripts/r.py".to_string()];
        let p = prescribe(&docs, "SKILL_DIR=/w/s; ls \"$SKILL_DIR\" ; claude plugin details s 2>&1 | head -20; grep -A5 '\"Start\"' ~/.cfg | grep -q s && echo ok", &scripts);
        assert_eq!(lines_of(&p), [8, 12], "primary :8, also :12; ls, head and echo prescribe nothing");
        // The variable is the construct lint flags at :4, set under the same name.
        let ex = exhibited("SKILL_DIR=/w/s; ls \"$SKILL_DIR\"", "");
        let asks = shell::doc_asks(SKILL);
        assert_eq!(predicted_ask(&ex, &asks, &[8, 12]).map(|a| a.0), Some(4));
    }

    #[test]
    fn a_needs_approval_finding_needs_the_construct_in_the_call() {
        let d = doc(SKILL);
        let docs = [d.view()];
        let scripts = vec!["scripts/r.py".to_string()];
        let asks = shell::doc_asks(SKILL);
        // Absolute path, no variable: lands on the `--at` line, inherits no finding.
        let cmd = "python3 /w/s/scripts/r.py add --at 2027-03-01T09:00 --prompt x";
        let p = prescribe(&docs, cmd, &scripts);
        assert_eq!(lines_of(&p), [22]);
        assert_eq!(predicted_ask(&exhibited(cmd, "This command requires approval"), &asks, &[22]), None);
        // A different variable name set and used: the doc's variable used on :22 is set at :4.
        let cmd = "D=/w/s; python3 $D/scripts/r.py add --at 1 --prompt x";
        let p = prescribe(&docs, cmd, &scripts);
        assert_eq!(lines_of(&p), [22]);
        assert_eq!(predicted_ask(&exhibited(cmd, ""), &asks, &[22]).map(|a| (a.0, a.1.kind)), Some((4, AskKind::AssignedVariable)));
        // The reason text alone names the construct.
        let ex = exhibited("python3 x", "A variable set in this command can't be checked before it runs");
        assert_eq!(ex.len(), 1);
    }

    #[test]
    fn ties_land_nowhere() {
        let md = "```bash\npython3 scripts/r.py add --name a --x 1\npython3 scripts/r.py add --name b --y 2\n```\n";
        let d = doc(md);
        let p = prescribe(&[d.view()], "python3 scripts/r.py add --name z", &["scripts/r.py".to_string()]);
        assert!(p.lines().is_empty());
        assert!(p.tied());
        assert_eq!(p.tied_lines(), [(0, 2), (0, 3)], "the tie names its lines");
    }

    #[test]
    fn a_landed_part_names_the_lines_it_was_chosen_over() {
        let d = doc(SKILL);
        let docs = [d.view()];
        let scripts = vec!["scripts/r.py".to_string()];
        // `--at` + `--prompt`: :22 wins over the `--cron` example at :17, both `add`.
        let p = prescribe(&docs, "python3 /w/s/scripts/r.py add --at 1 --prompt x", &scripts);
        assert_eq!(lines_of(&p), [22]);
        assert_eq!(p.primary_others(), [(0, 17)]);
        assert!(p.tied_lines().is_empty());
    }
}
