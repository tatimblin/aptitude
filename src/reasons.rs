//! Plain text for Claude Code's permission reason codes (`permissionDecision.reasonCode` in
//! session logs), shortened from the messages Claude Code itself shows for them (2.1.334
//! binary and logged denials; `tests/fixtures/claude-2.1.332/FACTS.md` §8).
//!
//! Text output prints the plain text; `--json` keeps the code next to it. A code that is not
//! in [`REASONS`] prints as `unrecognized reason: <code>`.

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
    // Claude Code logs `unknown` when it records no reason.
    ("unknown", "no reason recorded"),
];

/// The plain text of a reason code. `subcommands:<a>+<b>` (several parts of a compound
/// command needing approval) lists each part's text; codes not in [`REASONS`] read
/// `unrecognized reason: <code>`.
pub fn describe(code: &str) -> String {
    if let Some(parts) = code.strip_prefix("subcommands:") {
        let texts: Vec<String> = parts.split('+').map(describe).collect();
        return format!("compound command parts need approval: {}", texts.join("; "));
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
        assert_eq!(describe("unknown"), "no reason recorded");
        assert_eq!(
            describe("subcommands:bashMiss:cd-compound-write+bashMiss:no-rule-match"),
            "compound command parts need approval: cd with a write operation; no allow rule matched"
        );
        assert_eq!(describe("bashMiss:net-redirect"), "unrecognized reason: bashMiss:net-redirect");
    }

    #[test]
    fn codes_are_unique() {
        for (i, (c, _)) in REASONS.iter().enumerate() {
            assert!(!REASONS[i + 1..].iter().any(|(d, _)| d == c), "{c} listed twice");
        }
    }
}
