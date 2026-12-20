//! Steering text a Bash result shows: a command that prints a skill file is a read of it,
//! however the command named the file (`R=dir; cat $R/x.md`, `cd dir && for f in *.md; do
//! cat "$f"; done`). Command parsing ([`super::paths::bash_reads`]) only sees literal
//! operands; the output shows what was read.
//!
//! A file is shown when the output holds most of it: of its distinct lines of at least
//! [`MIN_CHARS`] characters (trimmed), at least [`MIN_LINES`] exist and at least
//! [`MIN_SHARE_PCT`] percent appear as whole lines of the output. Most, not all: Claude Code
//! cuts a long Bash result in the middle (`... [N characters truncated] ...`), so a `cat` of
//! several files can show only the start of one and the end of another. A view of a few
//! lines (a `grep` hit, `head -5`) is not one; the command parsing still counts it with its
//! line range. Which lines were shown is [`span`]. Lines are compared by hash
//! ([`line_key`]); the output text is never kept.

use crate::trace::text_hash;

/// Shortest line (characters, trimmed) that counts: shorter ones (`---`, `## Steps`, a
/// fence) are too common to tell files apart.
pub const MIN_CHARS: usize = 16;
/// Fewest distinctive lines a file needs to be recognized in an output.
pub const MIN_LINES: usize = 3;
/// Share (percent) of a file's distinctive lines an output must hold to show the file.
pub const MIN_SHARE_PCT: usize = 50;

/// The hash of a line (trimmed), or `None` for a blank one.
fn any_key(line: &str) -> Option<u64> {
    let t = line.trim();
    (!t.is_empty()).then(|| text_hash(t))
}

/// The hash of a distinctive line (see the module docs), or `None` for one too short.
pub fn line_key(line: &str) -> Option<u64> {
    let t = line.trim();
    (t.chars().count() >= MIN_CHARS).then(|| text_hash(t))
}

/// The keys of an output's non-blank lines, sorted and deduplicated (what a session keeps
/// of a Bash result).
pub fn output_keys(text: &str) -> Vec<u64> {
    let mut v: Vec<u64> = text.lines().filter_map(any_key).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The keys of a file's distinctive lines, sorted and deduplicated.
pub fn file_keys<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<u64> {
    let mut v: Vec<u64> = lines.into_iter().filter_map(line_key).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Whether an output (its [`output_keys`]) shows a file (its [`file_keys`]).
pub fn shows(output: &[u64], file: &[u64]) -> bool {
    if file.len() < MIN_LINES {
        return false;
    }
    let found = file.iter().filter(|k| output.binary_search(k).is_ok()).count();
    found >= MIN_LINES && found * 100 >= file.len() * MIN_SHARE_PCT
}

/// The lines of a file (`lines`, one version of it) an output (its [`output_keys`]) shows:
/// `(first line, count)`, 1-based, from the first to the last distinctive line found,
/// widened over the blank and short lines next to them that the output also has (a short
/// heading above the first). `None` when no distinctive line is found.
pub fn span<'a>(output: &[u64], lines: impl IntoIterator<Item = &'a str>) -> Option<(u64, u64)> {
    let lines: Vec<&str> = lines.into_iter().collect();
    let has = |l: &str| any_key(l).is_none_or(|k| output.binary_search(&k).is_ok());
    let found: Vec<usize> =
        (0..lines.len()).filter(|&i| line_key(lines[i]).is_some_and(|k| output.binary_search(&k).is_ok())).collect();
    let (mut first, mut last) = (*found.first()?, *found.last()?);
    while first > 0 && has(lines[first - 1]) {
        first -= 1;
    }
    while last + 1 < lines.len() && has(lines[last + 1]) {
        last += 1;
    }
    Some((first as u64 + 1, (last - first) as u64 + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "# Debate protocol\n\nRules for the executor's rebuttal:\n\n- Quote the reviewer's exact criticism first.\n- Answer with evidence from the results, not opinion.\n- Concede when the reviewer is right.\n- Never rebut the same point twice.\n\n## Ruling\n\nThe reviewer rules on each point: SUSTAINED or OVERRULED.\nA sustained point stays in the weakness list.\n";

    fn lines(text: &str) -> String {
        text.lines().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn a_whole_file_in_the_output_is_shown() {
        let file = file_keys(DOC.lines());
        assert_eq!(file.len(), 8);
        let out = format!("=== debate-protocol.md\n{DOC}=== other.md\nsomething else entirely here\n");
        assert!(shows(&output_keys(&out), &file));
        assert_eq!(span(&output_keys(&out), DOC.lines()), Some((1, 13)));
        // Indentation and trailing spaces do not matter.
        let indented: String = DOC.lines().map(|l| format!("  {l}  \n")).collect();
        assert!(shows(&output_keys(&indented), &file));
    }

    #[test]
    fn the_end_of_a_file_cut_by_truncation_is_shown() {
        let file = file_keys(DOC.lines());
        let tail = format!("Exit code 1\n# Other file\n... [6122 characters truncated] ...\n{}", lines(&DOC.lines().skip(5).collect::<Vec<_>>().join("\n")));
        let out = output_keys(&tail);
        assert!(shows(&out, &file));
        assert_eq!(span(&out, DOC.lines()), Some((6, 8)));
    }

    #[test]
    fn a_partial_view_is_not_shown() {
        let file = file_keys(DOC.lines());
        // `head -5`: two of eight distinctive lines.
        let head = lines(&DOC.lines().take(5).collect::<Vec<_>>().join("\n"));
        assert!(!shows(&output_keys(&head), &file));
        // `grep -n reviewer`: prefixed lines never match.
        let grep = "5:- Quote the reviewer's exact criticism first.\n7:- Concede when the reviewer is right.\n12:The reviewer rules on each point: SUSTAINED or OVERRULED.\n";
        assert!(!shows(&output_keys(grep), &file));
        // `grep -h reviewer`: unprefixed, but three of eight lines.
        let grep_h = "- Quote the reviewer's exact criticism first.\n- Concede when the reviewer is right.\nThe reviewer rules on each point: SUSTAINED or OVERRULED.\n";
        assert!(!shows(&output_keys(grep_h), &file));
        assert_eq!(span(&output_keys("unrelated output line here\n"), DOC.lines()), None);
    }

    #[test]
    fn a_file_with_too_few_distinctive_lines_is_never_shown() {
        let file = file_keys("# Short\n\nOne line that is long enough.\n---\n".lines());
        assert!(!shows(&output_keys("# Short\n\nOne line that is long enough.\n---\nand more lines here ok\n"), &file));
    }
}
