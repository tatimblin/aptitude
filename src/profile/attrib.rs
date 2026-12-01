//! Attribution of session activity onto steering lines: what gives `profile --pprof` measured
//! depth below the file frame.
//!
//! - hot lines: each tool call traced to the steering line that names it (script,
//!   subcommand, flags, path, command), with its outcome;
//! - reads: `Read` (with `offset`/`limit`) and `Grep` content hits, per line read;
//! - residency: how many API calls each loaded file sat through after it entered context;
//! - edges: which reference line led to a skill file being opened.
//!
//! Facts only: a call is attributed only when one line is the unique best match; ambiguous
//! calls are counted in `unattributed`, never guessed.

use std::collections::BTreeMap;

use super::measure::Context;
use super::session::Session;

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
            ..Labels::default()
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
}

/// How long a loaded file stayed in context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Residency {
    /// Times it entered context.
    pub loads: u64,
    /// Sum over loads of (file tokens × API calls from the load to the session's end or the
    /// next compaction, inclusive).
    pub token_calls: u64,
    /// The same, priced in input-token equivalents: the first call writes the cache (1.25),
    /// each later call reads it (0.1).
    pub weighted: u64,
}

/// Everything attributed from a set of sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Attribution {
    /// `(repo-relative steering path, 1-based line, agent)` → hits; agent is `main` or `subagent`.
    pub lines: BTreeMap<(String, u32, String), LineHits>,
    /// Repo-relative steering path → residency.
    pub residency: BTreeMap<String, Residency>,
    /// `(from path, from line, to path)` → opens of `to` attributed to that reference line.
    pub edges: BTreeMap<(String, u32, String), u64>,
    /// Tool calls that matched no steering line, or tied between lines.
    pub unattributed: u64,
}

/// Attribute `sessions` onto the steering of `ctx`.
pub fn attribute(_ctx: &Context, _sessions: &[Session]) -> Attribution {
    Attribution::default()
}
