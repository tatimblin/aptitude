//! Plain text for Claude Code's permission reason codes (`permissionDecision.reasonCode` in
//! session logs), shortened from the messages Claude Code itself shows for them (2.1.334
//! binary and logged denials; `tests/fixtures/claude-2.1.332/FACTS.md` §8).
//!
//! Text output prints the plain text; `--json` keeps the code next to it. A code that is not
//! in [`REASONS`] prints as `unrecognized reason: <code>`.
//!
//! Claude Code's catch-all codes `unknown` and `other` say nothing on their own, so [`code`]
//! gives them a suffix read from the message Claude Code returned for the call
//! (`unknown:not-granted`, ...; [`REFINED`]). The suffix is aptitude's, the message is Claude
//! Code's; an unmatched message keeps the bare code.

/// Reason code → short plain text, with the Claude Code message it is taken from.
pub const REASONS: &[(&str, &str)] = &[
    // "This command requires approval"
    ("bashMiss:no-rule-match", "no allow rule matched"),
    // "A variable set in this command can't be checked before it runs"
    ("bashMiss:assigned-variable", "sets a variable"),
    // "<A variable | Quoted text | ...> in this command can't be checked before it runs"
    ("bashMiss:too-complex", "can't be checked before it runs"),
    // "This Bash command contains multiple operations. The following part requires approval: ..."
    ("subcommandResults", "compound command part needs approval"),
    // "Multiple directory changes in one command require approval for clarity"
    ("bashMiss:multi-cd", "multiple directory changes"),
    // "Compound command contains cd with write operation - manual approval required ..."
    ("bashMiss:cd-compound-write", "cd with a write operation"),
    // "Compound command contains cd with output redirection - manual approval required ..."
    ("bashMiss:cd-compound-redirect", "cd with output redirection"),
    // "A relative read after cd can't be checked against keys and sign-in files"
    ("bashMiss:cd-compound-read", "relative read after cd"),
    // "This command changes directory before running a version-control command, ..."
    ("bashMiss:cd-git-compound", "cd before a version-control command"),
    // "Process substitution requires manual approval"
    ("bashMiss:process-substitution", "process substitution"),
    // "This command uses shell operators that require approval for safety"
    ("bashMiss:shell-operators", "shell operators"),
    // "Only the first pass of a loop in this command could be checked, ..."
    ("bashMiss:loop-later-pass", "loop passes after the first can't be checked"),
    // "sed command requires approval (contains potentially dangerous operations)"
    ("bashMiss:sed-dangerous", "sed with potentially dangerous operations"),
    // "'export' operand '...' is runtime-determined ..."
    ("bashMiss:semantics", "operand is runtime-determined"),
    // "Claude requested permissions to read from <path>, but you haven't granted it yet."
    ("workingDir", "outside the working directories"),
    // "Permission for this command was denied by a built-in Claude Code safety check, ..."
    ("safetyCheck", "built-in safety check"),
    // "Permission to use Bash with command ..." (a rule passed on the command line)
    ("rule:cliArg", "command-line permission rule"),
    // "Permission for this action was denied by the Claude Code auto mode classifier. ..."
    ("classifier:auto-mode", "auto mode classifier"),
    // "The server-side auto mode classifier gave no verdict ..."
    ("classifier:auto-mode:unavailable", "auto mode classifier gave no verdict"),
    // A tool use the user rejected in plan mode.
    ("mode:plan", "rejected in plan mode"),
    // Claude Code logs `unknown` when it records no reason code ...
    ("unknown", "no reason code (Claude Code's message didn't say more)"),
    // ... and `other` for checks without a code of their own.
    ("other", "a check without a reason code (Claude Code's message didn't say more)"),
];

/// `(message fragment, suffix, plain text)`: how [`code`] refines `unknown` / `other` from
/// Claude Code's message, first match wins (session logs 2.1.332-2.1.334).
pub const REFINED: &[(&str, &str, &str)] = &[
    // "Claude requested permissions to use WebSearch, but you haven't granted it yet."
    ("Claude requested permissions to use ", "not-granted", "no allow rule for this tool"),
    // "Execute skill: <name>" (a Skill call nothing allowed)
    ("Execute skill: ", "not-granted", "no allow rule for this tool"),
    // "Claude requested permissions to write to <path>, but you haven't granted it yet."
    ("Claude requested permissions to ", "path-not-granted", "no allow rule for this path"),
    // "grep in '<path>' was blocked. For security, Claude Code may only search ... the allowed
    // working directories for this session"
    ("allowed working directories", "outside-working-dirs", "outside the working directories"),
    // "The user doesn't want to proceed with this tool use. ..."
    ("The user doesn't want to proceed", "user-rejected", "rejected by the user"),
    // "Path contains '..' traversal after a directory segment, which may follow a symlink ..."
    ("'..' traversal", "dotdot-path", "path with '..' after a directory"),
    // "This Bash command contains multiple operations. The following parts require approval: ..."
    ("contains multiple operations", "compound", "compound command part needs approval"),
];

/// The reason code to record for a denial: `raw` (`permissionDecision.reasonCode`), with
/// `unknown` / `other` refined by Claude Code's `message` for the call ([`REFINED`]).
pub fn code(raw: Option<&str>, message: &str) -> Option<String> {
    let raw = raw?;
    if raw != "unknown" && raw != "other" {
        return Some(raw.to_string());
    }
    Some(match REFINED.iter().find(|(frag, _, _)| message.contains(frag)) {
        Some((_, suffix, _)) => format!("{raw}:{suffix}"),
        None => raw.to_string(),
    })
}

/// The plain text of a reason code. `subcommands:<a>+<b>` (several parts of a compound
/// command needing approval) lists each part's text; codes not in [`REASONS`] read
/// `unrecognized reason: <code>`.
pub fn describe(code: &str) -> String {
    if let Some(parts) = code.strip_prefix("subcommands:") {
        let texts: Vec<String> = parts.split('+').map(describe).collect();
        return format!("compound command parts need approval: {}", texts.join("; "));
    }
    if let Some((_, suffix)) = code.split_once(':').filter(|(raw, _)| *raw == "unknown" || *raw == "other") {
        if let Some((_, _, text)) = REFINED.iter().find(|(_, s, _)| *s == suffix) {
            return (*text).to_string();
        }
    }
    match REASONS.iter().find(|(c, _)| *c == code) {
        Some((_, text)) => (*text).to_string(),
        None => format!("unrecognized reason: {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_read_as_plain_text() {
        assert_eq!(describe("bashMiss:no-rule-match"), "no allow rule matched");
        assert_eq!(describe("bashMiss:assigned-variable"), "sets a variable");
        assert_eq!(describe("subcommandResults"), "compound command part needs approval");
        assert_eq!(describe("unknown"), "no reason code (Claude Code's message didn't say more)");
        assert_eq!(describe("unknown:not-granted"), "no allow rule for this tool");
        assert_eq!(describe("other:dotdot-path"), "path with '..' after a directory");
        assert_eq!(
            describe("subcommands:bashMiss:cd-compound-write+bashMiss:no-rule-match"),
            "compound command parts need approval: cd with a write operation; no allow rule matched"
        );
        assert_eq!(describe("bashMiss:net-redirect"), "unrecognized reason: bashMiss:net-redirect");
    }

    #[test]
    fn catch_all_codes_are_refined_by_the_message() {
        let c = |raw, msg| code(Some(raw), msg);
        assert_eq!(c("unknown", "Claude requested permissions to use WebSearch, but you haven't granted it yet."), Some("unknown:not-granted".into()));
        assert_eq!(c("unknown", "Claude requested permissions to write to /tmp/x, but you haven't granted it yet."), Some("unknown:path-not-granted".into()));
        assert_eq!(c("unknown", "grep in '/x' was blocked. For security, Claude Code may only search for patterns in files from the allowed working directories for this session: '/w'"), Some("unknown:outside-working-dirs".into()));
        assert_eq!(c("unknown", "The user doesn't want to proceed with this tool use."), Some("unknown:user-rejected".into()));
        assert_eq!(c("other", "Path contains '..' traversal after a directory segment"), Some("other:dotdot-path".into()));
        assert_eq!(c("other", "something new"), Some("other".into()));
        assert_eq!(c("bashMiss:multi-cd", "Claude requested permissions to use Bash"), Some("bashMiss:multi-cd".into()));
        assert_eq!(code(None, "anything"), None);
        for (_, suffix, _) in REFINED {
            assert!(!describe(&format!("unknown:{suffix}")).starts_with("unrecognized"));
        }
    }

    #[test]
    fn codes_are_unique() {
        for (i, (c, _)) in REASONS.iter().enumerate() {
            assert!(!REASONS[i + 1..].iter().any(|(d, _)| d == c), "{c} listed twice");
        }
    }
}
