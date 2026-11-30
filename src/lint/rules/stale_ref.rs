//! `stale-ref`: a path, script, make target or npm script that steering mentions but that
//! does not exist.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{params, ref_candidates, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::{RefKind, Resolved};

const NAME: &str = "stale-ref";

/// Reports unfenced refs the parser marked [`Resolved::Missing`].
///
/// - A path or script that git history has seen (`git log --all -- <path>`) is reported at the
///   rule's severity: "`X` no longer exists (last seen in <sha>)".
/// - A path git has never seen is not reported by default: on real repos these were mostly
///   placeholders, runtime paths or files in sibling repos. Set `unresolved: true` to report
///   them at `info`.
/// - A missing make target or npm script is reported at the rule's severity.
/// - Refs inside fenced code blocks are skipped (they are usually examples).
pub struct StaleRef;

/// Parameters of [`StaleRef`].
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct StaleRefParams {
    /// Also report missing paths that never existed in git history (at `info`).
    unresolved: bool,
}

impl Rule for StaleRef {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "A path, script, make target or npm script that steering mentions no longer exists"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: StaleRefParams = match params(ctx, NAME, Layer::Fact) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let model = ctx.model;
        let mut seen_cache: HashMap<Vec<PathBuf>, Option<String>> = HashMap::new();
        let mut out = Vec::new();
        for item in &model.items {
            let Some(source) = model.source(&item.source) else {
                continue;
            };
            let mut reported = HashSet::new();
            for r in &item.refs {
                if r.resolved != Resolved::Missing || r.in_fence {
                    continue;
                }
                if !reported.insert((r.kind, r.value.as_str())) {
                    continue;
                }
                let mut d = match r.kind {
                    RefKind::Path | RefKind::Script => {
                        let cands = ref_candidates(model, source, r);
                        let last = seen_cache
                            .entry(cands.clone())
                            .or_insert_with(|| last_seen(ctx.root, &cands))
                            .clone();
                        match last {
                            Some(sha) => ctx.diag(
                                NAME,
                                Layer::Fact,
                                &item.source,
                                r.line,
                                format!("`{}` no longer exists (last seen in {sha})", r.value),
                            ),
                            None if !p.unresolved => continue,
                            None => {
                                let mut d = ctx.diag(
                                    NAME,
                                    Layer::Fact,
                                    &item.source,
                                    r.line,
                                    format!("`{}` doesn't exist", r.value),
                                );
                                d.severity = Severity::Info;
                                d.evidence.push(
                                    "never existed in git history; may be a placeholder or runtime path"
                                        .into(),
                                );
                                d
                            }
                        }
                    }
                    RefKind::MakeTarget => ctx.diag(
                        NAME,
                        Layer::Fact,
                        &item.source,
                        r.line,
                        format!("`make {}`: no such target", r.value),
                    ),
                    RefKind::NpmScript => ctx.diag(
                        NAME,
                        Layer::Fact,
                        &item.source,
                        r.line,
                        format!("`{}`: no such package.json script", r.value),
                    ),
                    _ => continue,
                };
                d.item_id = Some(item.id.clone());
                out.push(d);
            }
        }
        out
    }
}

/// Short SHA of the last commit (any branch) that touched any of `paths`, run in `root`.
/// `None` if no commit did, there are no paths, or `root` is not in a git repo.
fn last_seen(root: &Path, paths: &[PathBuf]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let out = Command::new("git")
        .arg("--literal-pathspecs")
        .args(["log", "--all", "--format=%h", "-1", "--"])
        .args(paths)
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{ItemKind, Qualifier, SourceKind};

    fn git(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn deleted_file_is_stale_with_sha() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        write(root, "scripts/deploy.sh", "echo hi");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "add"]);
        git(root, &["rm", "-q", "scripts/deploy.sh"]);
        git(root, &["commit", "-qm", "rm"]);

        let m = ModelBuilder::new(root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                3,
                "- Deploy with `scripts/deploy.sh`",
                vec![rf(
                    RefKind::Script,
                    "scripts/deploy.sh",
                    3,
                    Resolved::Missing,
                )],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Warning);
        assert!(
            d[0].message.contains("no longer exists (last seen in "),
            "{}",
            d[0].message
        );
        assert_eq!(
            (d[0].line, d[0].path.as_path()),
            (3, Path::new("CLAUDE.md"))
        );
        assert!(d[0].item_id.is_some());
    }

    #[test]
    fn never_existed_is_info_and_non_git_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                1,
                "- Output goes to `out/report.json`",
                vec![rf(RefKind::Path, "out/report.json", 1, Resolved::Missing)],
            )
            .build();
        assert!(run(&StaleRef, &m, "").is_empty(), "hidden by default");
        let d = run(&StaleRef, &m, "unresolved: true");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Info);
        assert_eq!(d[0].message, "`out/report.json` doesn't exist");
        assert!(d[0].evidence[0].contains("placeholder"));
    }

    #[test]
    fn fenced_existing_unknown_and_other_kinds_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut fenced = rf(RefKind::Path, "path/to/your/file.ts", 2, Resolved::Missing);
        fenced.in_fence = true;
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Code,
                1,
                "```\ncat path/to/your/file.ts\n```",
                vec![
                    fenced,
                    rf(RefKind::Path, "src/", 2, Resolved::Exists),
                    rf(RefKind::Path, "~/x", 2, Resolved::Unknown),
                    rf(RefKind::Command, "frobnicate", 2, Resolved::Missing),
                    rf(RefKind::Url, "https://x.invalid", 2, Resolved::Missing),
                ],
            )
            .build();
        assert!(run(&StaleRef, &m, "").is_empty());
    }

    #[test]
    fn skill_dir_script_checked_relative_to_skill() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        write(root, "skills/s/scripts/run.sh", "x");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "add"]);
        git(root, &["rm", "-q", "skills/s/scripts/run.sh"]);
        git(root, &["commit", "-qm", "rm"]);
        let mut r = rf(RefKind::Script, "scripts/run.sh", 4, Resolved::Missing);
        r.qualifier = Some(Qualifier::SkillDir);
        let m = ModelBuilder::new(root)
            .skill("skills/s")
            .item_refs(
                ItemKind::Bullet,
                4,
                "- Run `$SKILL_DIR/scripts/run.sh`",
                vec![r],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d[0].severity, Severity::Warning, "{:?}", d[0]);
    }

    #[test]
    fn make_target_missing() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                2,
                "- Run `make lint` first",
                vec![
                    rf(RefKind::MakeTarget, "lint", 2, Resolved::Missing),
                    rf(RefKind::MakeTarget, "lint", 2, Resolved::Missing),
                ],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Warning);
    }
}
