//! `aptitude lint --hook`: the body of the Claude Code `PostToolUse` hook installed by
//! `aptitude lint --install-hook`.
//!
//! Reads the hook payload on stdin (`tool_name`, `tool_input.file_path` (absolute), `cwd`,
//! ...; see `tests/fixtures/claude-2.1.332/FACTS.md` section 3). When the written file is a
//! steering source, lints the repo and reports only the warning/error findings in that file
//! that the edit introduced, on stderr with exit code 2 (Claude Code feeds that stderr back to
//! the model as a `hook_blocking_error`). Everything else exits 0, including any internal
//! error: a lint hook must never break the agent's work. Internal errors are silent unless
//! `APTITUDE_HOOK_DEBUG=1`; the one exception is an `.aptitude.yaml` that fails to parse,
//! which prints one line to stderr (still exit 0) when a possible steering file is edited, so
//! a broken config does not silently turn the hook off.
//!
//! Script rules (`command:`) never run here: the hook must be fast and free of side effects,
//! and it lints twice per edit, once inside the mirror below whose entries link into the real
//! repo. Script rules run in `aptitude lint` / CI only.
//!
//! A cheap path check comes first: unless the edited file could be a steering source (named
//! `CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md` or `SKILL.md`, under `.claude/` or `skills/`,
//! near a `SKILL.md`, or matched by `steering.include`), the hook exits 0 without building the
//! steering model.
//!
//! ## Which findings are "new"
//!
//! The same lint runs against the file's *baseline* content, and a current finding counts as
//! new unless the baseline lint has a finding with the same rule and message (digits stripped,
//! so line numbers and token counts don't matter). Findings are matched as a multiset, so a
//! second copy of an existing finding is still new. The baseline is the pre-edit content from
//! the payload (`tool_response.originalFile`, present for Edit) when there is one, since that
//! is the true "before"; else the file's content at `HEAD`. A file with neither (a new
//! untracked file, or a repo without git) has no baseline: every finding is new.
//!
//! The baseline lint runs in a temporary *mirror* of the repo rather than a git worktree (too
//! slow) or a copy of the repo (too big): every directory on the path to a steering source is
//! a real directory, steering sources are copied (the edited one with its HEAD content), and
//! every other entry, `.git` included, is a symlink to the original. References resolve exactly
//! as in the repo, git history (used by `stale-ref`) is the repo's own, and the cost is one
//! `read_dir` per directory that holds steering plus one copy per steering file. On platforms
//! without symlinks the other entries are left out, which can only hide findings (a ref that
//! exists looks stale at HEAD too, and matching findings are dropped).

use std::collections::{BTreeSet, HashMap};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::lint::{engine, Diagnostic, LintConfig, Severity};
use crate::steering::{SteeringConfig, SteeringModel};

/// Builds the steering model for a root. [`crate::steering::build`] in production; tests
/// pass a hand-written builder.
pub type BuildFn<'a> = &'a dyn Fn(&Path, &SteeringConfig) -> anyhow::Result<SteeringModel>;

/// The parts of a `PostToolUse` payload the hook uses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct HookInput {
    /// `Write`, `Edit`, `MultiEdit`, ...
    #[serde(default)]
    pub tool_name: String,
    /// The tool's input; only `file_path` is read.
    #[serde(default)]
    pub tool_input: ToolInput,
    /// The session's working directory.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// The tool's response; only `originalFile` (pre-edit content) is read.
    #[serde(default)]
    pub tool_response: serde_json::Value,
}

/// `tool_input` of a file-writing tool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ToolInput {
    /// Absolute path of the written file.
    #[serde(default)]
    pub file_path: Option<PathBuf>,
}

impl HookInput {
    /// Parse a hook payload.
    pub fn parse(json: &str) -> anyhow::Result<HookInput> {
        Ok(serde_json::from_str(json)?)
    }

    /// The file's content before the tool ran (`tool_response.originalFile`), if given.
    pub fn original_file(&self) -> Option<&str> {
        self.tool_response.get("originalFile").and_then(serde_json::Value::as_str)
    }
}

/// Run hook mode: read stdin, print new findings to stderr, return the exit code (0 or 2).
/// Never fails and never panics outward.
pub fn run() -> i32 {
    let debug = std::env::var("APTITUDE_HOOK_DEBUG").is_ok_and(|v| v == "1");
    if !debug {
        std::panic::set_hook(Box::new(|_| {}));
    }
    let mut stdin = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut stdin) {
        if debug {
            eprintln!("aptitude lint --hook: reading stdin: {e}");
        }
        return 0;
    }
    run_with(&stdin, &crate::steering::build, debug)
}

/// [`run`] on a given payload and model builder: prints the report (if any) to stderr and
/// returns the exit code. Errors and panics give 0, reported only when `debug`.
pub fn run_with(payload: &str, build: BuildFn, debug: bool) -> i32 {
    let (code, stderr) = outcome(payload, build, debug);
    if let Some(text) = stderr {
        eprint!("{text}");
    }
    code
}

/// [`run_with`] without the printing: the exit code and what to write to stderr.
pub fn outcome(payload: &str, build: BuildFn, debug: bool) -> (i32, Option<String>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| evaluate(payload, build)));
    match result {
        Ok(Ok(Some(report))) => (2, Some(report)),
        Ok(Ok(None)) => (0, None),
        Ok(Err(e)) => match e.downcast_ref::<BrokenConfig>() {
            Some(b) => (0, Some(format!("aptitude lint --hook: {}\n", b.0))),
            None => (0, debug.then(|| format!("aptitude lint --hook: internal error: {e:#}\n"))),
        },
        Err(_) => (0, debug.then(|| "aptitude lint --hook: internal panic\n".to_string())),
    }
}

/// An `.aptitude.yaml` that fails to load: the one internal error the hook always reports,
/// as a single line.
#[derive(Debug)]
pub struct BrokenConfig(pub String);

impl std::fmt::Display for BrokenConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BrokenConfig {}

/// Evaluate one hook payload: `Some(stderr report)` if the edit introduced warning/error
/// findings, `None` if there is nothing to say. A config that fails to load is a
/// [`BrokenConfig`] error when the edited file could be steering.
pub fn evaluate(payload: &str, build: BuildFn) -> anyhow::Result<Option<String>> {
    let input = HookInput::parse(payload)?;
    let original = input.original_file().map(|s| s.as_bytes().to_vec());
    let Some(file) = input.tool_input.file_path else {
        return Ok(None);
    };
    let cwd = input.cwd.unwrap_or_else(|| PathBuf::from("."));
    let file = cwd.join(file);
    let Ok(file) = file.canonicalize() else {
        return Ok(None);
    };
    let start = file.parent().unwrap_or(&file);
    let root = start
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cwd.canonicalize().unwrap_or(cwd));
    let Ok(rel) = file.strip_prefix(&root).map(Path::to_path_buf) else {
        return Ok(None);
    };
    let (cfg, cfg_path) = match LintConfig::discover(&root) {
        Ok(found) => found,
        Err(_) if !maybe_steering(&root, &rel, &[]) => return Ok(None),
        Err(e) => {
            let line = format!("{e:#}").lines().map(str::trim).collect::<Vec<_>>().join(" ");
            return Err(BrokenConfig(format!("{line}; the hook is off until it parses")).into());
        }
    };
    if !maybe_steering(&root, &rel, &cfg.steering.include) {
        return Ok(None);
    }
    let Some(diags) = findings_if_steering(&root, &rel, original.as_deref(), &cfg, cfg_path.as_deref(), build)?
    else {
        return Ok(None);
    };
    Ok((!diags.is_empty()).then(|| render(&rel, &diags)))
}

/// Cheap pre-check (no model build): could `rel` (repo-relative) be a steering source?
/// True for the built-in steering file names, anything under `.claude/` or `skills/`, files in
/// a directory with a `SKILL.md` up to 3 levels above, and `include` glob matches.
pub fn maybe_steering(root: &Path, rel: &Path, include: &[String]) -> bool {
    let name = rel.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    if matches!(name.as_ref(), "CLAUDE.md" | "CLAUDE.local.md" | "AGENTS.md" | "SKILL.md") {
        return true;
    }
    if rel.starts_with(".claude") || rel.starts_with("skills") {
        return true;
    }
    let skill_ancestor = rel
        .ancestors()
        .skip(1)
        .take(4)
        .filter(|d| !d.as_os_str().is_empty())
        .any(|d| root.join(d).join("SKILL.md").is_file());
    if skill_ancestor {
        return true;
    }
    let s: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let s = s.join("/");
    include
        .iter()
        .filter_map(|g| glob::Pattern::new(g.trim_end_matches('/')).ok())
        .any(|g| g.matches(&s))
}

/// Warning/error findings in `rel` (repo-relative) that its baseline doesn't have: the
/// pre-edit content `original` when given, else its HEAD version. Empty if `rel` is not a
/// steering source.
pub fn new_findings(
    root: &Path,
    rel: &Path,
    original: Option<&[u8]>,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    build: BuildFn,
) -> anyhow::Result<Vec<Diagnostic>> {
    Ok(findings_if_steering(root, rel, original, cfg, cfg_path, build)?.unwrap_or_default())
}

/// [`new_findings`], or `None` if `rel` is not a steering source.
fn findings_if_steering(
    root: &Path,
    rel: &Path,
    original: Option<&[u8]>,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    build: BuildFn,
) -> anyhow::Result<Option<Vec<Diagnostic>>> {
    let steering = super::steering_config(root, &cfg.steering);
    let model = build(root, &steering)?;
    if model.source(rel).is_none() {
        return Ok(None);
    }
    let current = file_findings(&model, cfg, cfg_path, rel)?;
    if current.is_empty() {
        return Ok(Some(current));
    }
    let Some(head) = original.map(<[u8]>::to_vec).or_else(|| head_content(root, rel)) else {
        return Ok(Some(current));
    };

    let tmp = tempfile::tempdir()?;
    let sources: Vec<PathBuf> = model.sources.iter().map(|s| s.path.clone()).collect();
    mirror(root, tmp.path(), &sources, rel, &head)?;
    let mirror_root = tmp.path().canonicalize()?;
    let mirror_cfg = cfg_path.map(|p| match p.strip_prefix(root) {
        Ok(r) => mirror_root.join(r),
        Err(_) => p.to_path_buf(),
    });
    let head_model = build(&mirror_root, &steering)?;
    let before = file_findings(&head_model, cfg, mirror_cfg.as_deref(), rel)?;

    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for d in &before {
        *seen.entry(key(d)).or_default() += 1;
    }
    Ok(Some(current
        .into_iter()
        .filter(|d| match seen.get_mut(&key(d)) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect()))
}

/// Lint `model` (without script rules) and keep the warning/error findings in `rel`.
fn file_findings(
    model: &SteeringModel,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    rel: &Path,
) -> anyhow::Result<Vec<Diagnostic>> {
    let mut result = engine::lint_without_scripts(model, cfg, cfg_path)?;
    result.diagnostics.retain(|d| d.path == rel && d.severity >= Severity::Warning);
    Ok(result.diagnostics)
}

/// Match key of a finding: rule and message with digit runs removed.
fn key(d: &Diagnostic) -> (String, String) {
    let msg: String = d.message.chars().filter(|c| !c.is_ascii_digit()).collect();
    (d.rule.clone(), msg)
}

/// `rel`'s content at HEAD, or `None` if untracked or not in a git repo.
fn head_content(root: &Path, rel: &Path) -> Option<Vec<u8>> {
    let spec: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let out = Command::new("git")
        .arg("show")
        .arg(format!("HEAD:{}", spec.join("/")))
        .current_dir(root)
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Build the mirror of `root` in `dst` (see the module docs): `sources` copied, `edited`
/// written with `content`, everything else symlinked.
fn mirror(root: &Path, dst: &Path, sources: &[PathBuf], edited: &Path, content: &[u8]) -> anyhow::Result<()> {
    let files: BTreeSet<&Path> = sources.iter().map(PathBuf::as_path).chain([edited]).collect();
    if files.iter().any(|f| f.components().any(|c| !matches!(c, Component::Normal(_)))) {
        anyhow::bail!("steering source path is not repo-relative");
    }
    let mut dirs: BTreeSet<&Path> = BTreeSet::new();
    for f in &files {
        dirs.extend(f.ancestors().skip(1));
    }
    for dir in &dirs {
        std::fs::create_dir_all(dst.join(dir))?;
        for entry in std::fs::read_dir(root.join(dir))? {
            let rel = dir.join(entry?.file_name());
            let to = dst.join(&rel);
            if dirs.contains(rel.as_path()) {
                continue;
            }
            if rel == edited {
                std::fs::write(&to, content)?;
            } else if files.contains(rel.as_path()) {
                std::fs::copy(root.join(&rel), &to)?;
            } else {
                link(&root.join(&rel), &to)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}

#[cfg(not(unix))]
fn link(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The stderr report for new findings in `rel`.
pub fn render(rel: &Path, diags: &[Diagnostic]) -> String {
    let mut out = format!("aptitude lint: {}\n", rel.display());
    for d in diags {
        let sev = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        };
        out.push_str(&format!("  {} {sev} {}: {}\n", d.line, d.rule, d.message));
    }
    out.push_str(
        "Fix these if they are wrong; aptitude ignores need a reason: \
         <!-- aptitude-ignore <rule>: <reason> -->\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steering::{
        fnv1a32, Item, ItemKind, Load, Ref, RefKind, Resolved, Source, SourceKind,
    };

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

    /// A tiny stand-in for the steering parser: every `CLAUDE.md` under `root` (not under
    /// `.git`) is a source, every non-blank line a bullet, and every backticked token with a
    /// `/` a path ref resolved against `root`.
    fn mini_build(root: &Path, _: &SteeringConfig) -> anyhow::Result<SteeringModel> {
        let mut sources = Vec::new();
        let mut items = Vec::new();
        for e in walkdir::WalkDir::new(root).into_iter().filter_entry(|e| e.file_name() != ".git") {
            let e = e?;
            if e.file_name() != "CLAUDE.md" {
                continue;
            }
            let rel = e.path().strip_prefix(root)?.to_path_buf();
            let text = std::fs::read_to_string(e.path())?;
            for (i, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let n = i as u32 + 1;
                let refs = line
                    .split('`')
                    .skip(1)
                    .step_by(2)
                    .filter(|t| t.contains('/'))
                    .map(|t| Ref {
                        kind: RefKind::Path,
                        value: t.into(),
                        line: n,
                        in_fence: false,
                        qualifier: None,
                        resolved: if root.join(t).exists() { Resolved::Exists } else { Resolved::Missing },
                    })
                    .collect();
                items.push(Item {
                    id: format!("{}#/{:08x}", rel.display(), fnv1a32(line.as_bytes())),
                    source: rel.clone(),
                    lines: (n, n),
                    kind: ItemKind::Bullet,
                    section: vec![],
                    text: line.into(),
                    tokens: 1,
                    refs,
                });
            }
            sources.push(Source {
                path: rel,
                kind: SourceKind::ClaudeMd,
                load: Load::Always,
                tokens: 1,
                frontmatter: None,
                skill: None,
            });
        }
        Ok(SteeringModel { version: 1, root: root.to_path_buf(), sources, items })
    }

    fn git(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// A git repo where `scripts/old.sh` and `scripts/gone.sh` existed and were deleted
    /// (so stale refs to them report at warning), with only `stale-ref` enabled.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        write(&root, ".aptitude.yaml", "rules:\n  stale-ref: warning\n");
        write(&root, "scripts/old.sh", "echo\n");
        write(&root, "scripts/gone.sh", "echo\n");
        write(&root, "src/keep.rs", "\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "scripts"]);
        git(&root, &["rm", "-q", "scripts/old.sh", "scripts/gone.sh"]);
        git(&root, &["commit", "-qm", "rm"]);
        (dir, root)
    }

    fn payload(file: &Path, cwd: &Path) -> String {
        serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": { "file_path": file, "old_string": "a", "new_string": "b" },
            "cwd": cwd,
        })
        .to_string()
    }

    #[test]
    fn parses_fixture_payloads() {
        let write = std::fs::read_to_string(format!(
            "{FIXTURES}/claude-2.1.332/hooks/posttooluse-stdin.json"
        ))
        .unwrap();
        let i = HookInput::parse(&write).unwrap();
        assert_eq!(i.tool_name, "Write");
        assert_eq!(i.tool_input.file_path.as_deref(), Some(Path::new("/private/tmp/aptv0/hook1/notes.md")));
        assert_eq!(i.cwd.as_deref(), Some(Path::new("/private/tmp/aptv0/hook1")));

        let edit = std::fs::read_to_string(format!(
            "{FIXTURES}/claude-2.1.332/hooks/posttooluse-stdin-edit.json"
        ))
        .unwrap();
        let i = HookInput::parse(&edit).unwrap();
        assert_eq!(i.tool_name, "Edit");
        assert_eq!(i.tool_input.file_path.as_deref(), Some(Path::new("/private/tmp/aptv0/hook2/notes.md")));

        let i = HookInput::parse(&std::fs::read_to_string(format!("{FIXTURES}/hook/bash.json")).unwrap()).unwrap();
        assert_eq!(i.tool_input.file_path, None);
        assert!(HookInput::parse("not json").is_err());
    }

    #[test]
    fn quiet_without_file_path_or_for_missing_or_non_steering_files() {
        let (_d, root) = repo();
        write(&root, "src/x.rs", "see `scripts/old.sh`\n");
        let bash = std::fs::read_to_string(format!("{FIXTURES}/hook/bash.json")).unwrap();
        assert_eq!(evaluate(&bash, &mini_build).unwrap(), None);
        assert_eq!(evaluate(&payload(&root.join("src/x.rs"), &root), &mini_build).unwrap(), None);
        assert_eq!(evaluate(&payload(&root.join("nope.md"), &root), &mini_build).unwrap(), None);
        // The fixture payloads point at files that no longer exist.
        let fx = std::fs::read_to_string(format!(
            "{FIXTURES}/claude-2.1.332/hooks/posttooluse-stdin.json"
        ))
        .unwrap();
        assert_eq!(evaluate(&fx, &mini_build).unwrap(), None);
    }

    #[test]
    fn reports_only_new_findings() {
        let (_d, root) = repo();
        write(&root, "CLAUDE.md", "# Repo\n\n- run `scripts/old.sh` first\n- see `src/keep.rs`\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "claude"]);

        // Unchanged file: the pre-existing stale ref is not reported.
        let p = payload(&root.join("CLAUDE.md"), &root);
        assert_eq!(evaluate(&p, &mini_build).unwrap(), None);

        // Add a second stale ref above the first (shifting its line): only the new one.
        write(
            &root,
            "CLAUDE.md",
            "# Repo\n\n- run `scripts/gone.sh` before committing\n- run `scripts/old.sh` first\n- see `src/keep.rs`\n",
        );
        let report = evaluate(&p, &mini_build).unwrap().expect("new finding");
        assert!(report.starts_with("aptitude lint: CLAUDE.md\n"), "{report}");
        assert!(report.contains("  3 warning stale-ref: `scripts/gone.sh` no longer exists"), "{report}");
        assert!(!report.contains("old.sh"), "{report}");
        assert!(report.contains("<!-- aptitude-ignore <rule>: <reason> -->"));

        // The same file reached through a payload whose cwd is a subdirectory.
        let p2 = payload(&root.join("CLAUDE.md"), &root.join("src"));
        assert_eq!(evaluate(&p2, &mini_build).unwrap(), Some(report));
    }

    #[test]
    fn untracked_file_reports_everything_and_info_stays_quiet() {
        let (_d, root) = repo();
        // Never-seen path: info, quiet. Deleted path: warning.
        write(&root, "db/CLAUDE.md", "- `scripts/never.sh`\n- `scripts/old.sh`\n");
        let report = evaluate(&payload(&root.join("db/CLAUDE.md"), &root), &mini_build)
            .unwrap()
            .unwrap();
        assert!(report.starts_with("aptitude lint: db/CLAUDE.md\n"));
        assert!(report.contains("2 warning stale-ref: `scripts/old.sh`"), "{report}");
        assert!(!report.contains("never.sh"), "{report}");
    }

    #[test]
    fn duplicate_of_existing_finding_is_new() {
        let (_d, root) = repo();
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "claude"]);
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n- also `scripts/old.sh` again\n");
        let report = evaluate(&payload(&root.join("CLAUDE.md"), &root), &mini_build)
            .unwrap()
            .unwrap();
        assert_eq!(report.matches("stale-ref").count(), 1, "{report}");
    }

    #[test]
    fn mirror_symlinks_non_steering_entries() {
        let (_d, root) = repo();
        write(&root, "CLAUDE.md", "now\n");
        write(&root, "a/b/CLAUDE.md", "nested\n");
        write(&root, "a/other.txt", "o\n");
        let tmp = tempfile::tempdir().unwrap();
        let srcs = [PathBuf::from("CLAUDE.md"), PathBuf::from("a/b/CLAUDE.md")];
        mirror(&root, tmp.path(), &srcs, Path::new("CLAUDE.md"), b"then\n").unwrap();
        let t = tmp.path();
        assert_eq!(std::fs::read_to_string(t.join("CLAUDE.md")).unwrap(), "then\n");
        assert_eq!(std::fs::read_to_string(t.join("a/b/CLAUDE.md")).unwrap(), "nested\n");
        assert!(!t.join("a").is_symlink() && !t.join("a/b/CLAUDE.md").is_symlink());
        #[cfg(unix)]
        {
            assert!(t.join("a/other.txt").is_symlink());
            assert!(t.join("src").is_symlink() && t.join(".git").is_symlink());
        }
        assert!(mirror(&root, tmp.path(), &[PathBuf::from("../x")], Path::new("CLAUDE.md"), b"").is_err());
    }

    #[test]
    fn exit_codes() {
        let (_d, root) = repo();
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n");
        let p = payload(&root.join("CLAUDE.md"), &root);
        assert_eq!(run_with(&p, &mini_build, false), 2);
        assert_eq!(run_with(&payload(&root.join("src/keep.rs"), &root), &mini_build, false), 0);
        assert_eq!(run_with("garbage", &mini_build, false), 0);
        let failing = |_: &Path, _: &SteeringConfig| -> anyhow::Result<SteeringModel> { anyhow::bail!("boom") };
        assert_eq!(run_with(&p, &failing, false), 0);
        let panicking = |_: &Path, _: &SteeringConfig| -> anyhow::Result<SteeringModel> { panic!("boom") };
        assert_eq!(run_with(&p, &panicking, false), 0);
    }

    #[test]
    fn broken_config_prints_one_line_and_exits_0() {
        let (_d, root) = repo();
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n");
        write(&root, ".aptitude.yaml", "rules: [unclosed\n");
        let (code, err) = outcome(&payload(&root.join("CLAUDE.md"), &root), &mini_build, false);
        assert_eq!(code, 0);
        let err = err.unwrap();
        assert!(err.starts_with("aptitude lint --hook: ") && err.contains(".aptitude.yaml"), "{err}");
        assert_eq!(err.lines().count(), 1, "{err}");
        // Not for a file that cannot be steering.
        assert_eq!(outcome(&payload(&root.join("src/keep.rs"), &root), &mini_build, false), (0, None));
        // The removed `hook:` keys are ignored, not an error.
        write(&root, ".aptitude.yaml", "hook: { note: x }\n");
        assert_eq!(outcome(&payload(&root.join("CLAUDE.md"), &root), &mini_build, false).0, 2);
    }

    fn payload_with_original(file: &Path, cwd: &Path, original: &str) -> String {
        serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": { "file_path": file, "old_string": "a", "new_string": "b" },
            "tool_response": { "filePath": file, "originalFile": original },
            "cwd": cwd,
        })
        .to_string()
    }

    #[test]
    fn original_file_is_the_baseline_when_present() {
        let (_d, root) = repo();
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "claude"]);
        // An earlier (uncommitted) edit added gone.sh; this edit only touches another line.
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n- `scripts/gone.sh`\n- more\n");
        let p = payload_with_original(&root.join("CLAUDE.md"), &root, "- `scripts/old.sh`\n- `scripts/gone.sh`\n");
        assert_eq!(evaluate(&p, &mini_build).unwrap(), None);
        // Without originalFile the HEAD baseline is used, and gone.sh counts as new.
        let report = evaluate(&payload(&root.join("CLAUDE.md"), &root), &mini_build).unwrap().unwrap();
        assert!(report.contains("gone.sh") && !report.contains("old.sh"), "{report}");

        // Untracked file (no HEAD): originalFile still suppresses the old findings.
        write(&root, "db/CLAUDE.md", "- `scripts/old.sh`\n- `scripts/gone.sh`\n");
        let p = payload_with_original(&root.join("db/CLAUDE.md"), &root, "- `scripts/old.sh`\n");
        let report = evaluate(&p, &mini_build).unwrap().unwrap();
        assert!(report.contains("gone.sh") && !report.contains("old.sh"), "{report}");
        // And with no baseline at all, everything is new.
        let report = evaluate(&payload(&root.join("db/CLAUDE.md"), &root), &mini_build).unwrap().unwrap();
        assert!(report.contains("gone.sh") && report.contains("old.sh"), "{report}");
    }

    #[test]
    fn script_rules_never_run_in_hook_mode() {
        let (_d, root) = repo();
        write(
            &root,
            ".aptitude.yaml",
            "rules:\n  stale-ref: warning\n  writer:\n    command: \"touch src/written-by-script written-by-script\"\n",
        );
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "claude"]);
        write(&root, "CLAUDE.md", "- `scripts/old.sh`\n- `scripts/gone.sh`\n");
        let report = evaluate(&payload(&root.join("CLAUDE.md"), &root), &mini_build).unwrap().unwrap();
        assert!(report.contains("gone.sh"), "{report}");
        assert!(!root.join("src/written-by-script").exists());
        assert!(!root.join("written-by-script").exists());

        // `aptitude lint` does run it (the test would be vacuous otherwise).
        let (cfg, cfg_path) = LintConfig::discover(&root).unwrap();
        let model = mini_build(&root, &cfg.steering).unwrap();
        engine::lint(&model, &cfg, cfg_path.as_deref(), None, &[]).unwrap();
        assert!(root.join("src/written-by-script").exists());
    }

    #[test]
    fn non_steering_edit_skips_the_model_build() {
        let (_d, root) = repo();
        write(&root, "src/x.rs", "see `scripts/old.sh`\n");
        let builds = std::cell::Cell::new(0);
        let counting = |r: &Path, c: &SteeringConfig| {
            builds.set(builds.get() + 1);
            mini_build(r, c)
        };
        assert_eq!(evaluate(&payload(&root.join("src/x.rs"), &root), &counting).unwrap(), None);
        assert_eq!(builds.get(), 0);
        write(&root, "CLAUDE.md", "- x\n");
        assert_eq!(evaluate(&payload(&root.join("CLAUDE.md"), &root), &counting).unwrap(), None);
        assert_eq!(builds.get(), 1);
    }

    #[test]
    fn maybe_steering_paths() {
        let (_d, root) = repo();
        write(&root, "tools/sk/SKILL.md", "x\n");
        write(&root, "tools/sk/references/a/b.md", "x\n");
        let yes = ["CLAUDE.md", "db/CLAUDE.local.md", "AGENTS.md", "x/SKILL.md", ".claude/rules/a.md",
            ".claude/settings.json", "skills/s/ref.md", "tools/sk/references/a/b.md", "docs/steer/x.md"];
        for p in yes {
            assert!(maybe_steering(&root, Path::new(p), &["docs/steer/*.md".into()]), "{p}");
        }
        for p in ["src/keep.rs", "README.md", "docs/other.md"] {
            assert!(!maybe_steering(&root, Path::new(p), &["docs/steer/*.md".into()]), "{p}");
        }
    }

    #[test]
    fn render_format() {
        let d = Diagnostic {
            rule: "stale-ref".into(),
            severity: Severity::Error,
            layer: crate::lint::Layer::Fact,
            origin: "x".into(),
            path: "CLAUDE.md".into(),
            line: 7,
            item_id: None,
            message: "m".into(),
            evidence: vec![],
        };
        let r = render(Path::new("CLAUDE.md"), &[d]);
        assert_eq!(r.lines().nth(1), Some("  7 error stale-ref: m"));
        assert_eq!(r.lines().count(), 3);
    }

    /// Live: install the hook in a temp repo, have Claude add a stale ref to CLAUDE.md, and
    /// check the session log carries the hook's blocking error. Requires `claude` and a prior
    /// `cargo build` (uses `target/debug/aptitude`).
    #[test]
    #[ignore]
    fn live_hook_feeds_back_new_stale_ref() {
        // The nearest ancestor of the test executable holding an `aptitude` binary
        // (`target/debug/aptitude`), unless APTITUDE_BIN says otherwise.
        let exe = std::env::current_exe().unwrap();
        let bin = std::env::var_os("APTITUDE_BIN").map(PathBuf::from).or_else(|| {
            exe.ancestors().skip(1).map(|d| d.join("aptitude")).find(|p| p.is_file())
        });
        let bin = bin.expect("run `cargo build` first (or set APTITUDE_BIN)");

        // Under $TMPDIR (never /private/tmp/claude-*, where CLAUDE.md doesn't load).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        write(&root, "scripts/missing.sh", "echo\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "add script"]);
        git(&root, &["rm", "-q", "scripts/missing.sh"]);
        write(&root, "CLAUDE.md", "# Project\n\n- Keep changes small.\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "rm script"]);

        let settings = root.join(".claude/settings.json");
        super::super::hook::install(&settings, &super::super::hook::hook_command(&bin)).unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "hook"]);

        let session_id = uuid::Uuid::new_v4().to_string();
        let out = Command::new("claude")
            .args([
                "--session-id",
                &session_id,
                "-p",
                // Backticked: the steering parser only treats code spans as path refs.
                "Add a line to CLAUDE.md saying: run `scripts/missing.sh` before committing",
                "--permission-mode",
                "acceptEdits",
                "--setting-sources",
                "project",
                "--model",
                "haiku",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let md = std::fs::read_to_string(root.join("CLAUDE.md")).unwrap();
        assert!(md.contains("scripts/missing.sh"), "{md}");

        let projects = dirs::home_dir().unwrap().join(".claude/projects");
        let session = std::fs::read_dir(&projects)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path().join(format!("{session_id}.jsonl")))
            .find(|p| p.exists());
        let log = std::fs::read_to_string(session.expect("session log")).unwrap();
        let hit = log.lines().any(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
            v["attachment"]["type"] == "hook_blocking_error"
                && v["attachment"].to_string().contains("scripts/missing.sh")
        });
        assert!(hit, "no hook_blocking_error mentioning scripts/missing.sh in the session log");
    }
}
