//! Golden snapshots of the `aptitude` binary's output: `lint`, `profile` (text, JSON, a
//! decoded `--pprof`), `run --stats`, `run --list-tests` (plain and `--without`), `analyze`,
//! and `--help`. Each case runs the real binary on a fixture and compares its exit code,
//! stdout and stderr with `tests/golden/<case>.txt`.
//!
//! `UPDATE_GOLDEN=1 cargo test --test golden` rewrites the files; review the diff.
//!
//! Only what is genuinely non-deterministic is normalized: the temp directories (`<TMP>`), this
//! checkout (`<REPO>`), and the pprof `time_nanos` field (never printed). Content never is.
//! Nothing here starts an agent or a grader: `run` is only `--stats` / `--list-tests`, and no
//! analyzed test has a `stdout:` assertion.
//!
//! Fixtures (all synthetic), under `tests/fixtures/`:
//! - `lint-seeded/`, copied into a git repo with fixed dates; a second commit adds what the
//!   diff rules (`--base`) report;
//! - `golden/project/`: a repo with CLAUDE.md, settings, the `notes` skill (SKILL.md, a
//!   reference, a script) and two tests sharing the skill as context;
//! - `golden/sessions/`: two user sessions for `profile --sessions` (`{{ROOT}}` = the project
//!   copy): a skill invocation, Read with offset/limit, a Grep hit, a `sed -n` read, denials
//!   (`bashMiss:assigned-variable`, `bashMiss:no-rule-match`, `unknown` refined from its
//!   message), prompts approved once and for the session, an errored call, a tie;
//! - `golden/runs/` + `golden/ledger.jsonl`: run logs and the ledger for `run --stats`,
//!   `run --list-tests` and `profile --runs`: two steering versions of one test, two tests
//!   sharing a context, new / still / gone and expected denials, `without_context` and
//!   `variant` arms, a v1 record and logs that are gone. The current versions' hashes are the
//!   real ones, so plans reuse those runs;
//! - `golden/gen.py` writes `sessions/`, `runs/` and `ledger.jsonl`;
//! - `golden/analyze/`: tests for `analyze` on the scrubbed `claude-2.1.332` logs.
#![cfg(feature = "yaml")]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MANIFEST: &str = env!("CARGO_MANIFEST_DIR");

fn manifest() -> &'static Path {
    Path::new(MANIFEST)
}

fn fixtures() -> PathBuf {
    manifest().join("tests/fixtures")
}

/// Length of every scratch base path. Session logs carry absolute paths (an injected
/// skill's `Base directory for this skill: <dir>` counts toward its tokens), so the base is
/// padded to a fixed length and the numbers do not depend on where `$TMPDIR` is.
const BASE_LEN: usize = 200;

/// A scratch area: a temp dir padded to [`BASE_LEN`] (its `home/` is `HOME`, so no real
/// `~/.claude` is read) and the replacements that make its paths stable.
struct Scratch {
    _dir: tempfile::TempDir,
    base: PathBuf,
    subs: Vec<(String, String)>,
    failures: Vec<String>,
}

impl Scratch {
    fn new() -> Scratch {
        let dir = tempfile::tempdir().unwrap();
        let canon = dir.path().canonicalize().unwrap();
        let used = canon.to_string_lossy().len() + 1;
        assert!(used < BASE_LEN - 8, "temp dir {} is too long for the golden tests", canon.display());
        let base = canon.join("p".repeat(BASE_LEN - used));
        std::fs::create_dir_all(base.join("home")).unwrap();
        std::fs::create_dir_all(base.join("projects")).unwrap();
        let mut subs = Vec::new();
        let b = base.to_string_lossy().into_owned();
        // macOS: `/var/...` and `/private/var/...` name the same directory.
        if let Some(rest) = b.strip_prefix("/private") {
            subs.push((rest.to_string(), "<TMP>".to_string()));
        }
        subs.push((b, "<TMP>".to_string()));
        for p in [manifest().canonicalize().unwrap().to_string_lossy().into_owned(), MANIFEST.to_string()] {
            subs.push((p, "<REPO>".to_string()));
        }
        // Longest first, so a path is never replaced by a prefix of it.
        subs.sort_by_key(|s| std::cmp::Reverse(s.0.len()));
        subs.dedup();
        Scratch { _dir: dir, base, subs, failures: Vec::new() }
    }

    fn path(&self) -> PathBuf {
        self.base.clone()
    }

    fn normalize(&self, s: &str) -> String {
        let mut s = s.to_string();
        for (from, to) in &self.subs {
            s = s.replace(from.as_str(), to);
        }
        // aptitude's own version (pprof comments): a release must not churn the goldens.
        s.replace(concat!("aptitude ", env!("CARGO_PKG_VERSION")), "aptitude <VERSION>")
    }

    fn cmd(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_aptitude"))
            .current_dir(cwd)
            .args(args)
            .env("HOME", self.path().join("home"))
            .env("TZ", "UTC")
            .env_remove("NO_COLOR")
            .env_remove("COLUMNS")
            .env_remove("APTITUDE_ATTRIB_ROOT")
            .env_remove("APTITUDE_ATTRIB_USER")
            .env_remove("APTITUDE_HOOK_DEBUG")
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap()
    }

    /// Run `aptitude args` in `cwd` and compare with the golden `name`.
    fn case(&mut self, name: &str, cwd: &Path, args: &[&str]) -> Output {
        let out = self.cmd(cwd, args);
        let text = self.render(args, &out, None);
        self.check(name, &text);
        out
    }

    fn render(&self, args: &[&str], out: &Output, extra: Option<(&str, &str)>) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "$ aptitude {}", self.normalize(&args.join(" ")));
        let _ = writeln!(s, "exit: {}", out.status.code().map_or("signal".to_string(), |c| c.to_string()));
        let _ = writeln!(s, "--- stdout");
        s.push_str(&self.normalize(&String::from_utf8_lossy(&out.stdout)));
        if !out.stderr.is_empty() {
            let _ = writeln!(s, "\n--- stderr");
            s.push_str(&self.normalize(&String::from_utf8_lossy(&out.stderr)));
        }
        if let Some((title, body)) = extra {
            let _ = writeln!(s, "\n--- {title}");
            s.push_str(&self.normalize(body));
        }
        s
    }

    /// Compare `text` with `tests/golden/<name>.txt` (or write it with `UPDATE_GOLDEN=1`).
    fn check(&mut self, name: &str, text: &str) {
        let file = manifest().join("tests/golden").join(format!("{name}.txt"));
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
            return;
        }
        let want = std::fs::read_to_string(&file).unwrap_or_default();
        if want != text {
            let actual = Path::new(env!("CARGO_TARGET_TMPDIR")).join("golden").join(format!("{name}.txt"));
            std::fs::create_dir_all(actual.parent().unwrap()).unwrap();
            std::fs::write(&actual, text).unwrap();
            self.failures.push(format!(
                "{name}: output differs from the golden{}\n  diff -u {} {}\n{}",
                if want.is_empty() { " (missing; UPDATE_GOLDEN=1 writes it)" } else { "" },
                file.display(),
                actual.display(),
                first_difference(&want, text)
            ));
        }
    }

    fn finish(self) {
        assert!(self.failures.is_empty(), "{} golden(s) differ:\n\n{}", self.failures.len(), self.failures.join("\n\n"));
    }
}

fn first_difference(want: &str, got: &str) -> String {
    let (w, g): (Vec<&str>, Vec<&str>) = (want.lines().collect(), got.lines().collect());
    let i = w.iter().zip(&g).position(|(a, b)| a != b).unwrap_or(w.len().min(g.len()));
    format!(
        "  first difference at line {}:\n  - {}\n  + {}",
        i + 1,
        w.get(i).copied().unwrap_or("<end of file>"),
        g.get(i).copied().unwrap_or("<end of file>")
    )
}

fn copy_dir(from: &Path, to: &Path) {
    for e in walkdir::WalkDir::new(from).into_iter().filter_map(Result::ok) {
        let rel = e.path().strip_prefix(from).unwrap();
        let dest = to.join(rel);
        if e.file_type().is_dir() {
            std::fs::create_dir_all(&dest).unwrap();
        } else if e.file_type().is_file() {
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::copy(e.path(), &dest).unwrap();
        }
    }
}

/// `{{ROOT}}` → `root` in every line of `from`, written to `to`.
fn render_template(from: &Path, to: &Path, root: &Path) {
    let text = std::fs::read_to_string(from).unwrap().replace("{{ROOT}}", &root.to_string_lossy());
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::write(to, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .current_dir(dir)
        .args(["-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "golden")
        .env("GIT_AUTHOR_EMAIL", "golden@example.invalid")
        .env("GIT_COMMITTER_NAME", "golden")
        .env("GIT_COMMITTER_EMAIL", "golden@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
}

/// The golden project, copied to `<TMP>/project` with its ledger and run logs (and a `.git`
/// marker, so it is the project root), plus the user sessions in `<TMP>/sessions`.
fn project(s: &Scratch) -> PathBuf {
    let src = fixtures().join("golden");
    let root = s.path().join("project");
    copy_dir(&src.join("project"), &root);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    render_template(&src.join("ledger.jsonl"), &root.join(".aptitude/runs.jsonl"), &root);
    for (dir, to) in [("runs", root.join("runs")), ("sessions", s.path().join("sessions"))] {
        for e in std::fs::read_dir(src.join(dir)).unwrap() {
            let p = e.unwrap().path();
            render_template(&p, &to.join(p.file_name().unwrap()), &root);
        }
    }
    root
}

// ---------------------------------------------------------------------------------------
// lint
// ---------------------------------------------------------------------------------------

const SKILL: &str = "skills/seeded-skill/SKILL.md";
const GUIDE: &str = "skills/seeded-skill/references/guide.md";

#[test]
fn lint() {
    let mut s = Scratch::new();
    let repo = s.path().join("lint");
    copy_dir(&fixtures().join("lint-seeded"), &repo);
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "seeded"]);

    // The seeded defects (tests/lint_seeded.rs checks the set; this the rendering).
    s.case("lint-text", &repo, &["lint"]);
    s.case("lint-json", &repo, &["lint", "--json"]);
    s.case("lint-max-warnings", &repo, &["lint", "--max-warnings", "0", "--rule", "needs-approval", "--rule", "duplicate"]);
    s.case("lint-path", &repo, &["lint", SKILL]);

    // A base commit for the diff rules: a section the description still promises, steps in
    // another order, and troubleshooting lines that later move to a reference file.
    let skill = std::fs::read_to_string(repo.join(SKILL)).unwrap();
    let guide = std::fs::read_to_string(repo.join(GUIDE)).unwrap();
    let trouble = "- If the run script fails, delete the cache directory and retry it.\n\
                   - If the check hangs, kill the stale lock process before you retry.\n\
                   - Logs for each run live under the scratch directory of that run.\n";
    let base_skill = format!(
        "{skill}\n## Steps\n\n1. Build the project with make build.\n2. Run the checks with the run script.\n3. Ship the build to staging.\n\n\
         ## Troubleshooting\n\n{trouble}\n## Planted fixture\n\nThis planted fixture exists for testing the linter.\n"
    );
    std::fs::write(repo.join(SKILL), &base_skill).unwrap();
    git(&repo, &["commit", "-q", "-am", "base"]);
    git(&repo, &["tag", "base"]);
    let head_skill = format!(
        "{skill}\n## Steps\n\n1. Ship the build to staging.\n2. Build the project with make build.\n3. Run the checks with the run script.\n"
    );
    std::fs::write(repo.join(SKILL), head_skill).unwrap();
    std::fs::write(repo.join(GUIDE), format!("{guide}\n## Troubleshooting\n\n{trouble}")).unwrap();
    s.case("lint-base-text", &repo, &["lint", "--base", "base"]);
    s.case("lint-base-json", &repo, &["lint", "--base", "base", "--json"]);
    s.case("lint-base-all", &repo, &["lint", "--base", "base", "--all"]);
    s.finish();
}

// ---------------------------------------------------------------------------------------
// profile
// ---------------------------------------------------------------------------------------

#[test]
fn profile() {
    let mut s = Scratch::new();
    let root = project(&s);
    let r = root.to_string_lossy().into_owned();
    let sessions = s.path().join("sessions/*.jsonl").to_string_lossy().into_owned();
    let projects = s.path().join("projects").to_string_lossy().into_owned();
    let user = ["profile", &r, "--sessions", &sessions, "--projects-dir", &projects];
    let with = |extra: &[&str]| -> Vec<String> { user.iter().chain(extra).map(|x| x.to_string()).collect() };

    // The static view: no sessions anywhere (the projects dir is empty, `--runs` off).
    let empty = s.path().join("empty/*.jsonl").to_string_lossy().into_owned();
    s.case("profile-static", &root, &["profile", &r, "--sessions", &empty, "--projects-dir", &projects]);

    s.case("profile-sessions-text", &root, &args(&with(&[])));
    s.case("profile-sessions-json", &root, &args(&with(&["--json"])));
    s.case("profile-sessions-files", &root, &args(&with(&["--files"])));

    let pb = s.path().join("user.pb.gz").to_string_lossy().into_owned();
    let a = with(&["--pprof", &pb]);
    let out = s.cmd(&root, &args(&a));
    let dump = pprof_dump(&std::fs::read(&pb).unwrap());
    let text = s.render(&args(&a), &out, Some(("pprof user.pb.gz", &dump)));
    s.check("profile-sessions-pprof", &text);

    // Aptitude runs from the ledger: labeled by test, arm, model and steering hash.
    let runs = ["profile", &r, "--runs", "--projects-dir", &projects];
    s.case("profile-runs-text", &root, &runs);
    s.case("profile-runs-json", &root, &[&runs[..], &["--json"]].concat());
    let pb = s.path().join("runs.pb.gz").to_string_lossy().into_owned();
    let a: Vec<&str> = [&runs[..], &["--pprof", &pb, "--pprof-split", "arm"]].concat();
    let out = s.cmd(&root, &a);
    let mut dump = String::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(s.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("runs."))
        .collect();
    files.sort();
    // The combined profile in full; each arm's split file as a summary (the samples are the
    // combined profile's, partitioned by the `arm` label).
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        let _ = writeln!(dump, "=== {name}");
        let gz = std::fs::read(&f).unwrap();
        dump.push_str(&if name == "runs.pb.gz" { pprof_dump(&gz) } else { pprof_summary(&gz) });
    }
    let text = s.render(&a, &out, Some(("pprof runs.*.pb.gz", &dump)));
    s.check("profile-runs-pprof-split", &text);
    s.finish();
}

fn args(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// A minimal protobuf reader for the pprof `Profile` message, enough to print it stably.
mod pb {
    pub type Fields = Vec<(u64, u64, Vec<u8>)>;

    fn varint(b: &[u8], i: &mut usize) -> u64 {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = b[*i];
            *i += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return v;
            }
            shift += 7;
        }
    }

    /// `(field, varint value, bytes)` for each field of a message (varint and
    /// length-delimited wire types only, as pprof uses).
    pub fn fields(b: &[u8]) -> Fields {
        let (mut out, mut i) = (Vec::new(), 0);
        while i < b.len() {
            let key = varint(b, &mut i);
            match key & 7 {
                0 => out.push((key >> 3, varint(b, &mut i), vec![])),
                2 => {
                    let n = varint(b, &mut i) as usize;
                    out.push((key >> 3, 0, b[i..i + n].to_vec()));
                    i += n;
                }
                w => panic!("unexpected wire type {w}"),
            }
        }
        out
    }

    pub fn num(fs: &Fields, f: u64) -> u64 {
        fs.iter().find(|x| x.0 == f).map_or(0, |x| x.1)
    }

    /// Repeated varint field `f`, packed or not.
    pub fn repeated(fs: &Fields, f: u64) -> Vec<u64> {
        let mut v = Vec::new();
        for (field, n, bytes) in fs {
            if *field != f {
                continue;
            }
            if bytes.is_empty() {
                v.push(*n);
            } else {
                let mut i = 0;
                while i < bytes.len() {
                    v.push(varint(bytes, &mut i));
                }
            }
        }
        v
    }
}

/// The gunzipped profile's top-level fields and its string table.
fn pprof_decode(gz: &[u8]) -> (pb::Fields, Vec<String>) {
    use std::io::Read;
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(gz).read_to_end(&mut raw).unwrap();
    let top = pb::fields(&raw);
    let strings = top.iter().filter(|x| x.0 == 6).map(|x| String::from_utf8(x.2.clone()).unwrap()).collect();
    (top, strings)
}

/// Sample types, default type and comments.
fn pprof_header(top: &pb::Fields, st: &dyn Fn(u64) -> String) -> String {
    use pb::*;
    let mut out = String::new();
    let types: Vec<String> =
        top.iter().filter(|x| x.0 == 1).map(|x| fields(&x.2)).map(|fs| format!("{}/{}", st(num(&fs, 1)), st(num(&fs, 2)))).collect();
    let _ = writeln!(out, "sample types: {}", types.join(", "));
    let _ = writeln!(out, "default sample type: {}", st(num(top, 14)));
    for c in repeated(top, 13) {
        let _ = writeln!(out, "comment: {}", st(c));
    }
    out
}

/// The profile in brief: the header, the sample count, each sample type's total and the
/// distinct string labels.
fn pprof_summary(gz: &[u8]) -> String {
    use pb::*;
    use std::collections::BTreeSet;
    let (top, strings) = pprof_decode(gz);
    let st = |i: u64| strings.get(i as usize).cloned().unwrap_or_else(|| format!("<bad string {i}>"));
    let mut out = pprof_header(&top, &st);
    let samples: Vec<Fields> = top.iter().filter(|x| x.0 == 2).map(|x| fields(&x.2)).collect();
    let mut totals: Vec<i64> = Vec::new();
    let mut labels = BTreeSet::new();
    for fs in &samples {
        for (i, v) in repeated(fs, 2).into_iter().enumerate() {
            if totals.len() <= i {
                totals.resize(i + 1, 0);
            }
            totals[i] += v as i64;
        }
        for x in fs.iter().filter(|x| x.0 == 3) {
            let l = fields(&x.2);
            if num(&l, 2) != 0 {
                labels.insert(format!("{}={}", st(num(&l, 1)), st(num(&l, 2))));
            }
        }
    }
    let _ = writeln!(out, "samples: {}", samples.len());
    let totals: Vec<String> = totals.iter().map(i64::to_string).collect();
    let _ = writeln!(out, "totals: {}", totals.join(" "));
    let _ = writeln!(out, "labels: {}", labels.into_iter().collect::<Vec<_>>().join(", "));
    out
}

/// The profile as text: sample types, default type, comments, then every sample as its
/// root-first stack (`function @ file:line`, string table resolved), values and labels,
/// sorted. `time_nanos` is left out (the only field that changes run to run).
fn pprof_dump(gz: &[u8]) -> String {
    use pb::*;
    use std::collections::HashMap;
    let (top, strings) = pprof_decode(gz);
    let st = |i: u64| strings.get(i as usize).cloned().unwrap_or_else(|| format!("<bad string {i}>"));
    let msgs = |f: u64| top.iter().filter(|x| x.0 == f).map(|x| fields(&x.2)).collect::<Vec<_>>();
    let mut out = pprof_header(&top, &st);
    for m in msgs(3) {
        let _ = writeln!(
            out,
            "mapping: file {} has_functions {} has_filenames {} has_line_numbers {} has_inline_frames {}",
            st(num(&m, 5)),
            num(&m, 7),
            num(&m, 8),
            num(&m, 9),
            num(&m, 10)
        );
    }
    let funcs: HashMap<u64, String> = msgs(5)
        .iter()
        .map(|fs| {
            let sys = num(fs, 3);
            let sys = if sys == 0 { String::new() } else { format!(" [system {}]", st(sys)) };
            (num(fs, 1), format!("{} @ {} (start {}){sys}", st(num(fs, 2)), st(num(fs, 4)), num(fs, 5)))
        })
        .collect();
    let locs: HashMap<u64, String> = msgs(4)
        .iter()
        .map(|fs| {
            let lines: Vec<String> = fs
                .iter()
                .filter(|x| x.0 == 4)
                .map(|x| {
                    let ln = fields(&x.2);
                    format!("{} :{}", funcs.get(&num(&ln, 1)).cloned().unwrap_or_default(), num(&ln, 2))
                })
                .collect();
            (num(fs, 1), lines.join(" | "))
        })
        .collect();
    let mut samples: Vec<String> = msgs(2)
        .iter()
        .map(|fs| {
            let mut s = String::new();
            let mut frames: Vec<&String> = repeated(fs, 1).iter().map(|i| &locs[i]).collect();
            frames.reverse();
            for (depth, f) in frames.iter().enumerate() {
                let _ = writeln!(s, "  {}{f}", "  ".repeat(depth));
            }
            let vals: Vec<String> = repeated(fs, 2).iter().map(|v| (*v as i64).to_string()).collect();
            let _ = writeln!(s, "  values: {}", vals.join(" "));
            let mut labels: Vec<String> = fs
                .iter()
                .filter(|x| x.0 == 3)
                .map(|x| {
                    let l = fields(&x.2);
                    if num(&l, 2) != 0 {
                        format!("{}={}", st(num(&l, 1)), st(num(&l, 2)))
                    } else {
                        let unit = num(&l, 4);
                        format!("{}={}{}", st(num(&l, 1)), num(&l, 3) as i64, if unit == 0 { String::new() } else { format!(" {}", st(unit)) })
                    }
                })
                .collect();
            labels.sort();
            if !labels.is_empty() {
                let _ = writeln!(s, "  labels: {}", labels.join(", "));
            }
            s
        })
        .collect();
    samples.sort();
    let _ = writeln!(out, "samples: {}", samples.len());
    for (i, s) in samples.iter().enumerate() {
        let _ = writeln!(out, "sample {i}:\n{s}");
    }
    out
}

// ---------------------------------------------------------------------------------------
// run --stats, run --list-tests
// ---------------------------------------------------------------------------------------

#[test]
fn run_stats() {
    let mut s = Scratch::new();
    let root = project(&s);
    s.case("stats-text", &root, &["run", "--stats"]);
    s.case("stats-by-context", &root, &["run", "--stats", "--by", "context"]);
    s.case("stats-json", &root, &["run", "--stats", "--json"]);
    s.case("stats-by-context-json", &root, &["run", "--stats", "--by", "context", "--json"]);
    s.case("stats-one-test", &root, &["run", "--stats", "tests/add-note/test.aptitude.yaml"]);
    s.finish();
}

#[test]
fn run_list_tests() {
    let mut s = Scratch::new();
    let root = project(&s);
    // The project, with its ledger: estimates from history.
    s.case("list-tests-project", &root, &["run", "--list-tests"]);
    s.case("list-tests-project-json", &root, &["run", "--list-tests", "--json"]);
    s.case("list-tests-without-context", &root, &["run", "--list-tests", "--without-context", "--runs", "2"]);
    let item = ".claude/skills/notes/SKILL.md:12";
    s.case("list-tests-without-item", &root, &["run", "--without", item, "--list-tests"]);
    s.case("list-tests-without-item-json", &root, &["run", "--without", item, "--list-tests", "--json"]);

    // examples/ (copied without any local ledger or ignored files).
    let ex = s.path().join("ex");
    std::fs::create_dir_all(ex.join(".git")).unwrap();
    for e in walkdir::WalkDir::new(manifest().join("examples"))
        .into_iter()
        .filter_entry(|e| !matches!(e.file_name().to_str(), Some("integrations" | ".aptitude")))
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
    {
        let rel = e.path().strip_prefix(manifest()).unwrap();
        std::fs::create_dir_all(ex.join(rel).parent().unwrap()).unwrap();
        std::fs::copy(e.path(), ex.join(rel)).unwrap();
    }
    s.case("list-tests-examples", &ex, &["run", "--list-tests", "examples"]);
    s.case("list-tests-examples-json", &ex, &["run", "--list-tests", "examples", "--json"]);
    s.finish();
}

// ---------------------------------------------------------------------------------------
// analyze
// ---------------------------------------------------------------------------------------

#[test]
fn analyze() {
    let mut s = Scratch::new();
    let root = project(&s);
    // The project's run logs: denials prescribed by the installed skill's lines.
    for (name, log) in [
        ("analyze-run-old", "a0000001-1111-4000-8000-000000000001"),
        ("analyze-run-new", "a0000004-1111-4000-8000-000000000004"),
        // The skill's script exits with an error.
        ("analyze-run-script-error", "a0000008-1111-4000-8000-000000000008"),
    ] {
        let log = format!("runs/{log}.jsonl");
        s.case(name, &root, &["analyze", "tests/add-note/test.aptitude.yaml", &log]);
    }
    s.case(
        "analyze-run-list",
        &root,
        &["analyze", "tests/list-notes/test.aptitude.yaml", "runs/l0000010-1111-4000-8000-000000000010.jsonl"],
    );
    // The scrubbed Claude Code 2.1.332 logs.
    let fx = fixtures();
    let claude = fx.join("claude-2.1.332");
    for (name, test, log) in [
        ("analyze-outcomes", "outcomes", "outcomes/11111111-0000-4000-8000-000000000001.jsonl"),
        ("analyze-skills", "skills", "skills/invoke.jsonl"),
        ("analyze-subagents", "subagents", "subagents/22222222-0000-4000-8000-000000000002.jsonl"),
    ] {
        let t = fx.join(format!("golden/analyze/{test}.aptitude.yaml"));
        let (t, l) = (t.to_string_lossy().into_owned(), claude.join(log).to_string_lossy().into_owned());
        s.case(name, manifest(), &["analyze", &t, &l]);
    }
    s.finish();
}

// ---------------------------------------------------------------------------------------
// --help
// ---------------------------------------------------------------------------------------

#[test]
fn help() {
    let mut s = Scratch::new();
    let here = s.path();
    s.case("help", &here, &["--help"]);
    for sub in ["lint", "run", "profile", "flamegraph", "analyze", "agents", "log"] {
        s.case(&format!("help-{sub}"), &here, &[sub, "--help"]);
    }
    s.finish();
}
