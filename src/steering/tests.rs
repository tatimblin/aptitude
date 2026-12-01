//! Model-level tests over `tests/fixtures/steering` and temporary repos.

use std::path::{Path, PathBuf};

use super::*;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/steering")
}

fn model() -> SteeringModel {
    build(&fixture(), &SteeringConfig::default()).unwrap()
}

/// The ref on `line` of `path` whose value is `value`.
fn find_ref<'a>(m: &'a SteeringModel, path: &str, value: &str) -> &'a Ref {
    m.items
        .iter()
        .filter(|i| i.source == Path::new(path))
        .flat_map(|i| &i.refs)
        .find(|r| r.value == value)
        .unwrap_or_else(|| panic!("no ref {value} in {path}"))
}

fn line_of(path: &str, needle: &str) -> u32 {
    let s = std::fs::read_to_string(fixture().join(path)).unwrap();
    s.lines().position(|l| l.contains(needle)).unwrap() as u32 + 1
}

#[test]
fn discovers_sources_and_load_modes() {
    let m = model();
    let got: Vec<(String, SourceKind, Load)> = m
        .sources
        .iter()
        .map(|s| {
            (
                s.path.to_string_lossy().replace('\\', "/"),
                s.kind,
                s.load.clone(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("CLAUDE.md".into(), SourceKind::ClaudeMd, Load::Always),
            (
                ".claude/rules/facts.md".into(),
                SourceKind::ClaudeRules,
                Load::Always
            ),
            (
                ".claude/rules/x.md".into(),
                SourceKind::ClaudeRules,
                Load::PathGlob {
                    globs: vec!["src/**/*.ts".into(), "db/**".into()]
                }
            ),
            (
                ".claude/settings.json".into(),
                SourceKind::Settings,
                Load::Unknown
            ),
            // The fixture has a root CLAUDE.md, so Claude Code does not load AGENTS.md.
            ("AGENTS.md".into(), SourceKind::AgentsMd, Load::OnDemand),
            (
                "db/CLAUDE.md".into(),
                SourceKind::ClaudeMd,
                Load::OnRead { dir: "db".into() }
            ),
            (
                "skills/demo/SKILL.md".into(),
                SourceKind::Skill,
                Load::OnInvoke {
                    listed_tokens: cost::tokens(
                        "demoA demo skill for the steering model fixture. Use when testing.",
                        4.0
                    )
                }
            ),
            (
                "skills/demo/references/more.md".into(),
                SourceKind::SkillFile,
                Load::OnDemand
            ),
            (
                "skills/demo/scripts/run.py".into(),
                SourceKind::SkillFile,
                Load::OnDemand
            ),
        ]
    );
    let skill = m.source(Path::new("skills/demo/SKILL.md")).unwrap();
    assert_eq!(skill.skill.as_deref(), Some("demo"));
    assert_eq!(skill.frontmatter.as_ref().unwrap()["name"], "demo");
    let script = m.source(Path::new("skills/demo/scripts/run.py")).unwrap();
    assert_eq!((script.skill.as_deref(), script.tokens), (Some("demo"), 0));
    assert!(m
        .items
        .iter()
        .all(|i| i.source != Path::new("skills/demo/scripts/run.py")));
    let settings = m.source(Path::new(".claude/settings.json")).unwrap();
    assert_eq!(
        settings.frontmatter.as_ref().unwrap()["permissions"]["deny"][0],
        "Bash(npm *)"
    );
    // `real/` holds sample SKILL.md files outside any skills dir: not discovered.
    assert!(m.sources.iter().all(|s| !s.path.starts_with("real")));
}

#[test]
fn source_tokens_are_whole_file() {
    let m = model();
    let content = std::fs::read_to_string(fixture().join("CLAUDE.md")).unwrap();
    assert_eq!(
        m.source(Path::new("CLAUDE.md")).unwrap().tokens,
        cost::tokens(&content, 4.0)
    );
    let cfg = SteeringConfig {
        chars_per_token: 2.0,
        ..Default::default()
    };
    let m2 = build(&fixture(), &cfg).unwrap();
    assert_eq!(
        m2.source(Path::new("CLAUDE.md")).unwrap().tokens,
        cost::tokens(&content, 2.0)
    );
}

#[test]
fn skills_discovery() {
    let s = discover::skills(&fixture()).unwrap();
    assert_eq!(
        s,
        vec![SkillDir {
            name: "demo".into(),
            dir: "skills/demo".into(),
            skill_md: "skills/demo/SKILL.md".into()
        }]
    );
}

#[test]
fn ids_ordinals_and_sections() {
    let m = model();
    let ids: Vec<&str> = m
        .items
        .iter()
        .filter(|i| i.source == Path::new("CLAUDE.md") && i.text.contains("Use `pnpm install`"))
        .map(|i| i.id.as_str())
        .collect();
    let h = format!("{:08x}", fnv1a32(b"- Use `pnpm install`, never npm."));
    assert_eq!(
        ids,
        vec![
            format!("CLAUDE.md#fixture-repo/tooling/{h}"),
            format!("CLAUDE.md#fixture-repo/tooling/{h}.2"),
            format!("CLAUDE.md#fixture-repo/tooling/{h}.3"),
        ]
    );
    let top = m.item_at(Path::new("CLAUDE.md"), 1).unwrap();
    assert_eq!(
        (top.kind, top.id.starts_with("CLAUDE.md#/")),
        (ItemKind::Heading, true)
    );
    // A heading's section is its parents, not its earlier siblings.
    let ports = m
        .item_at(Path::new("CLAUDE.md"), line_of("CLAUDE.md", "## Ports"))
        .unwrap();
    assert_eq!(ports.section, vec!["Fixture repo"]);
    let unique: std::collections::BTreeSet<_> = m.items.iter().map(|i| &i.id).collect();
    assert_eq!(unique.len(), m.items.len());
}

#[test]
fn ids_survive_inserted_lines() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::read_to_string(fixture().join("CLAUDE.md")).unwrap();
    std::fs::write(dir.path().join("CLAUDE.md"), &base).unwrap();
    let a = build(dir.path(), &SteeringConfig::default()).unwrap();
    let shifted = base.replacen("## Tooling\n", "## Tooling\n\nA new first paragraph.\n", 1);
    std::fs::write(dir.path().join("CLAUDE.md"), shifted).unwrap();
    let b = build(dir.path(), &SteeringConfig::default()).unwrap();
    for item in &a.items {
        let moved = b
            .item(&item.id)
            .unwrap_or_else(|| panic!("lost {}", item.id));
        assert_eq!(moved.text, item.text);
        if item.lines.0 > 6 {
            assert_eq!(moved.lines.0, item.lines.0 + 2);
        }
    }
    assert_eq!(b.items.len(), a.items.len() + 1);
}

#[test]
fn parser_cases_on_fixture() {
    let m = model();
    let at = |needle: &str| {
        m.item_at(Path::new("CLAUDE.md"), line_of("CLAUDE.md", needle))
            .unwrap()
    };
    // A list item owns its indented fence (with `#` lines) and the trailing continuation.
    let setup = at("- Setup steps:");
    assert_eq!(setup.kind, ItemKind::Bullet);
    assert_eq!(
        setup.lines,
        (
            line_of("CLAUDE.md", "- Setup steps:"),
            line_of("CLAUDE.md", "Then verify")
        )
    );
    assert!(m.items.iter().all(|i| !i.text.starts_with("  # install")));
    // 12-row table is one item.
    let table = at("| Service | Port |");
    assert_eq!(table.kind, ItemKind::Table);
    assert_eq!(table.lines.1 - table.lines.0 + 1, 14);
    // Top-level fence is a Code item and its `#` line is not a heading.
    let code = at("# Not a heading");
    assert_eq!(code.kind, ItemKind::Code);
    assert_eq!(code.section, vec!["Fixture repo", "Code"]);
    // Paragraph-per-line file.
    let facts: Vec<_> = m
        .items
        .iter()
        .filter(|i| i.source == Path::new(".claude/rules/facts.md"))
        .collect();
    assert_eq!(facts.len(), 4);
    assert!(facts
        .iter()
        .all(|i| i.kind == ItemKind::Paragraph && i.lines.0 == i.lines.1));
    // Frontmatter: one item per key, with `description` on its own line.
    let fm: Vec<_> = m
        .items
        .iter()
        .filter(|i| {
            i.source == Path::new("skills/demo/SKILL.md") && i.kind == ItemKind::Frontmatter
        })
        .collect();
    assert_eq!(fm.len(), 2);
    assert!(fm[1].text.starts_with("description:"));
    assert_eq!(fm[1].lines, (3, 3));
    // Item tokens.
    assert_eq!(setup.tokens, cost::tokens(&setup.text, 4.0));
}

#[test]
fn ref_classification_and_resolution() {
    let m = model();
    let r = |v: &str| find_ref(&m, "CLAUDE.md", v);
    let check = |v: &str, kind: RefKind, resolved: Resolved| {
        let x = r(v);
        assert_eq!((x.kind, x.resolved), (kind, resolved), "{v}");
    };
    check("check", RefKind::MakeTarget, Resolved::Exists);
    check("deploy", RefKind::MakeTarget, Resolved::Missing);
    check("lint", RefKind::NpmScript, Resolved::Exists);
    check("build", RefKind::NpmScript, Resolved::Exists);
    check("serve", RefKind::NpmScript, Resolved::Missing);
    check("pnpm", RefKind::Command, Resolved::Unknown);
    check("git", RefKind::Command, Resolved::Unknown);
    check("cargo", RefKind::Command, Resolved::Unknown);
    check("docs/guide.md", RefKind::Path, Resolved::Exists);
    check("docs/missing.md", RefKind::Path, Resolved::Missing);
    check("docs/gone.md", RefKind::Path, Resolved::Missing);
    check("scripts/build.sh", RefKind::Script, Resolved::Exists);
    check("https://example.com/x", RefKind::Url, Resolved::Unknown);
    check("demo", RefKind::Skill, Resolved::Exists);
    assert_eq!(r("demo").qualifier, Some(Qualifier::SlashCommand));
    let help = r("help");
    assert_eq!(
        (help.kind, help.qualifier, help.resolved),
        (
            RefKind::Command,
            Some(Qualifier::SlashCommand),
            Resolved::Unknown
        )
    );
    // Never resolved.
    for v in [
        "plans/YYYY-Www.md",
        "domains/<name>.md",
        "@scope/pkg",
        "/22",
        "/",
        "src/*.rs",
        "notes/today.md",
    ] {
        assert_eq!(r(v).resolved, Resolved::Unknown, "{v}");
    }
    assert_eq!(r("notes/today.md").qualifier, Some(Qualifier::Home));
    // Command lines inside a fence nested in a list item.
    let fenced: Vec<_> = m
        .items
        .iter()
        .find(|i| i.text.starts_with("- Setup steps:"))
        .unwrap()
        .refs
        .iter()
        .map(|r| (r.kind, r.value.as_str(), r.in_fence))
        .collect();
    assert_eq!(
        fenced,
        vec![
            (RefKind::Command, "pnpm", true),
            (RefKind::MakeTarget, "check", true)
        ]
    );
    // Nested CLAUDE.md: Makefile found up the tree, bare file next to it.
    assert_eq!(
        find_ref(&m, "db/CLAUDE.md", "migrate").resolved,
        Resolved::Exists
    );
    assert_eq!(
        find_ref(&m, "db/CLAUDE.md", "schema.sql").resolved,
        Resolved::Exists
    );
}

#[test]
fn skill_qualified_refs() {
    let m = model();
    let skill_refs: Vec<_> = m
        .items
        .iter()
        .filter(|i| i.source == Path::new("skills/demo/SKILL.md"))
        .flat_map(|i| i.refs.iter())
        .filter(|r| r.kind != RefKind::Command)
        .map(|r| {
            (
                r.kind,
                r.value.as_str(),
                r.qualifier,
                r.resolved,
                r.in_fence,
            )
        })
        .collect();
    assert_eq!(
        skill_refs,
        vec![
            (
                RefKind::Script,
                "scripts/run.py",
                Some(Qualifier::SkillDir),
                Resolved::Exists,
                true
            ),
            (
                RefKind::Script,
                "scripts/gone.py",
                Some(Qualifier::SkillDir),
                Resolved::Missing,
                true
            ),
            (
                RefKind::Script,
                "scripts/run.py",
                Some(Qualifier::PluginRoot),
                Resolved::Exists,
                true
            ),
            (
                RefKind::Path,
                "references/more.md",
                None,
                Resolved::Exists,
                false
            ),
            (
                RefKind::Path,
                "references/absent.md",
                None,
                Resolved::Missing,
                false
            ),
        ]
    );
    // A skill reference file resolves skill-relative paths against the skill dir.
    assert_eq!(
        find_ref(&m, "skills/demo/references/more.md", "scripts/run.py").resolved,
        Resolved::Exists
    );
    assert_eq!(
        find_ref(&m, "skills/demo/references/more.md", "../SKILL.md").resolved,
        Resolved::Exists
    );
}

#[test]
fn discovery_skips_and_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |p: &str, s: &str| {
        let f = root.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    for p in [
        "CLAUDE.md",
        ".claude/CLAUDE.md",
        "node_modules/x/CLAUDE.md",
        "target/CLAUDE.md",
        ".git/CLAUDE.md",
        ".hidden/CLAUDE.md",
        "__pycache__/CLAUDE.md",
        ".claude/worktrees/w/CLAUDE.md",
        "vendor/CLAUDE.md",
        "pkg/CLAUDE.md",
        "pkg/sub/AGENTS.md",
        "notes/extra.md",
        ".claude/skills/s1/SKILL.md",
        ".claude/skills/s1/ref.md",
    ] {
        write(p, "# x\n\n- item\n");
    }
    let cfg = SteeringConfig {
        include: vec!["notes/*.md".into()],
        exclude: vec!["vendor".into()],
        chars_per_token: 4.0,
    };
    let m = build(root, &cfg).unwrap();
    let paths: Vec<String> = m
        .sources
        .iter()
        .map(|s| s.path.to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(
        paths,
        vec![
            ".claude/CLAUDE.md",
            "CLAUDE.md",
            ".claude/skills/s1/SKILL.md",
            ".claude/skills/s1/ref.md",
            "notes/extra.md",
            "pkg/CLAUDE.md",
            "pkg/sub/AGENTS.md",
        ]
    );
    assert_eq!(m.sources[0].load, Load::Always);
    assert_eq!(
        m.source(Path::new("notes/extra.md")).unwrap().load,
        Load::Unknown
    );
    assert_eq!(
        m.source(Path::new("notes/extra.md")).unwrap().kind,
        SourceKind::ClaudeMd
    );
    // Skill name falls back to the directory name.
    assert_eq!(
        m.source(Path::new(".claude/skills/s1/SKILL.md"))
            .unwrap()
            .skill
            .as_deref(),
        Some("s1")
    );
}

#[test]
fn real_skills_parse() {
    for name in ["keyboard-sounds", "volo-sports"] {
        let src = std::fs::read_to_string(fixture().join(format!("real/{name}/SKILL.md"))).unwrap();
        let doc = markdown::parse(&src);
        assert_eq!(doc.frontmatter.as_ref().unwrap()["name"], name);
        let lines = markdown::split_lines(&src);
        // Every fence delimiter is inside some block, never a heading; no `#` heading
        // items come from inside fences.
        for b in &doc.blocks {
            if b.kind == ItemKind::Heading {
                assert!(lines[b.start as usize - 1].starts_with('#'));
                assert_eq!(b.lines[0].fence, markdown::Fence::None);
            }
            assert!(b.end >= b.start);
            assert!(!b.lines.last().unwrap().text.trim().is_empty());
        }
        // Blocks don't overlap and are in order.
        for w in doc.blocks.windows(2) {
            assert!(
                w[0].end < w[1].start,
                "{name}: {:?} overlaps {:?}",
                (w[0].start, w[0].end),
                (w[1].start, w[1].end)
            );
        }
    }
    // keyboard-sounds: step 2 owns its indented bash fence; the 4-row table is one item.
    let src = std::fs::read_to_string(fixture().join("real/keyboard-sounds/SKILL.md")).unwrap();
    let doc = markdown::parse(&src);
    let step2 = doc
        .blocks
        .iter()
        .find(|b| b.lines[0].text.starts_with("2. **Cut the pack**"))
        .unwrap();
    assert!(step2.text().contains("--publishable"));
    assert!(step2.text().contains("never commit"));
    let table = doc
        .blocks
        .iter()
        .find(|b| b.kind == ItemKind::Table)
        .unwrap();
    assert_eq!(table.end - table.start + 1, 5);
    // volo-sports: `$SKILL_DIR` scripts in fences.
    let src = std::fs::read_to_string(fixture().join("real/volo-sports/SKILL.md")).unwrap();
    let doc = markdown::parse(&src);
    let headings = doc
        .blocks
        .iter()
        .filter(|b| b.kind == ItemKind::Heading)
        .count();
    assert_eq!(
        headings,
        src.lines().filter(|l| l.starts_with('#')).count() - comment_lines(&src)
    );
}

/// Lines starting with `#` inside fences.
fn comment_lines(src: &str) -> usize {
    let mut in_fence = false;
    let mut n = 0;
    for l in src.lines() {
        if l.trim_start().starts_with("```") {
            in_fence = !in_fence;
        } else if in_fence && l.starts_with('#') {
            n += 1;
        }
    }
    n
}

/// Real-repo false positives of `Resolved::Missing` (hand-labeled corpus): paths relative to
/// a folder the prose names, build output, stock placeholder names, and `bun run <file>`.
#[test]
fn missing_only_when_clearly_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |p: &str, s: &str| {
        let f = root.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    write("roles/web/defaults/main.yml", "x");
    write("plugin/core/result.ts", "x");
    write("tools/cli.ts", "x");
    write(".gitignore", "build/\n");
    write("build/.keep", "");
    write("package.json", r#"{"scripts":{"build":"x"}}"#);
    write(
        "CLAUDE.md",
        "# R\n\n\
         - Role secrets go in the role's own `defaults/main.yml`.\n\
         - One result type (`core/result.ts`).\n\
         - Output lands in `build/index.js`.\n\
         - Import as `./x.js`, never `./x.ts`.\n\
         - Run `bun run tools/cli.ts` or `bun tools/gone.ts`; then `bun run build`, `bun run nope`.\n\
         - Stale: `roles/web/old.yml` and `tools/old.ts`.\n",
    );
    let vcs = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .is_ok_and(|s| s.success());
    let m = build(root, &SteeringConfig::default()).unwrap();
    let res = |v: &str| find_ref(&m, "CLAUDE.md", v).resolved;
    assert_eq!(res("defaults/main.yml"), Resolved::Unknown);
    assert_eq!(res("core/result.ts"), Resolved::Unknown);
    if vcs {
        assert_eq!(res("build/index.js"), Resolved::Unknown);
    }
    assert_eq!(res("./x.js"), Resolved::Unknown);
    assert_eq!(res("./x.ts"), Resolved::Unknown);
    let cli = find_ref(&m, "CLAUDE.md", "tools/cli.ts");
    assert_eq!(
        (cli.kind, cli.resolved),
        (RefKind::Script, Resolved::Exists)
    );
    let gone = find_ref(&m, "CLAUDE.md", "tools/gone.ts");
    assert_eq!(
        (gone.kind, gone.resolved),
        (RefKind::Script, Resolved::Missing)
    );
    assert_eq!(res("build"), Resolved::Exists);
    assert_eq!(find_ref(&m, "CLAUDE.md", "nope").kind, RefKind::NpmScript);
    assert_eq!(res("nope"), Resolved::Missing);
    assert_eq!(res("roles/web/old.yml"), Resolved::Missing);
    assert_eq!(res("tools/old.ts"), Resolved::Missing);
}

#[test]
fn skill_path_into_repo_skills_folder_can_be_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |p: &str, s: &str| {
        let f = root.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, s).unwrap();
    };
    write("skills/new-name/references/mixing.md", "x");
    write(
        "skills/new-name/SKILL.md",
        "---\nname: new-name\ndescription: Use when testing.\n---\n\n\
         - Levels: `skills/old-name/references/mixing.md`.\n\
         - Project file: `src/app/main.ts`.\n",
    );
    let m = build(root, &SteeringConfig::default()).unwrap();
    let res = |v: &str| find_ref(&m, "skills/new-name/SKILL.md", v).resolved;
    assert_eq!(res("skills/old-name/references/mixing.md"), Resolved::Missing);
    // Paths in the user's project stay unknown.
    assert_eq!(res("src/app/main.ts"), Resolved::Unknown);
}
