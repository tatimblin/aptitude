//! Attribution: which steering line a tool call, a read or a skill-file open belongs to. One
//! answer, shared by run evidence ([`crate::evidence`], a denied call in one run) and
//! `profile` ([`crate::profile`], every call of every session).
//!
//! - [`command`]: a Bash command against doc lines (its simple commands, each on its unique
//!   best line, with basis, runners-up and ties);
//! - [`ask`]: the `needs-approval` finding that predicted a denial;
//! - [`versions`]: the version of a file a session saw (logged text, git) and the line diff
//!   that maps it onto the working tree.
//!
//! Facts only: a call lands on a line only when that line is the unique best match; a tie
//! lands nowhere ([`Match::Tie`]), never guessed.

pub mod ask;
pub mod command;
pub mod versions;

/// A line of a doc: `(doc index, 1-based line)`.
pub type Line = (usize, u32);

/// Where something landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match<T> {
    /// Nothing matches.
    None,
    /// Two or more candidates tie for the best match.
    Tie(Vec<T>),
    /// The unique best candidate.
    One(T),
}

/// The unique best of `(score, candidate)` pairs.
pub fn unique_best<T: Ord + Clone>(mut cands: Vec<(u32, T)>) -> Match<T> {
    cands.sort();
    cands.dedup();
    let Some((best, one)) = cands.last().cloned() else { return Match::None };
    if cands.iter().filter(|c| c.0 == best).count() > 1 {
        Match::Tie(cands.into_iter().filter(|c| c.0 == best).map(|c| c.1).collect())
    } else {
        Match::One(one)
    }
}
