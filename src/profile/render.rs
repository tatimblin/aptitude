//! Text rendering and ordering of a [`Profile`].

use std::collections::BTreeMap;

use super::measure::Profile;

/// Row order for every table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum SortKey {
    /// Most sessions / invocations / opens first.
    #[default]
    Count,
    /// Most tokens first.
    Tokens,
    /// By name.
    Name,
}

/// Sort every table of `p` by `key` and keep at most `top` rows per table (skill files: per
/// skill).
pub fn order(p: &mut Profile, key: SortKey, top: Option<usize>) {
    match key {
        SortKey::Name => {
            p.loaded.sort_by(|a, b| a.source.cmp(&b.source));
            p.skills.sort_by(|a, b| a.skill.cmp(&b.skill));
            p.skill_files.sort_by(|a, b| a.skill.cmp(&b.skill));
            for f in &mut p.skill_files {
                f.files.sort_by(|a, b| a.path.cmp(&b.path));
            }
        }
        SortKey::Count => {
            p.loaded.sort_by(|a, b| b.sessions_loaded.cmp(&a.sessions_loaded).then(b.loads.cmp(&a.loads)).then(a.source.cmp(&b.source)));
            p.skills.sort_by(|a, b| b.invocations.cmp(&a.invocations).then(b.listed_sessions.cmp(&a.listed_sessions)).then(a.skill.cmp(&b.skill)));
            p.skill_files.sort_by(|a, b| b.invocations.cmp(&a.invocations).then(a.skill.cmp(&b.skill)));
            for f in &mut p.skill_files {
                f.files.sort_by(|a, b| b.opened.cmp(&a.opened).then(a.path.cmp(&b.path)));
            }
            if let Some(s) = &mut p.sections {
                s.sort_by(|a, b| a.skill.cmp(&b.skill).then(b.hot.cmp(&a.hot)).then(a.line.cmp(&b.line)));
            }
        }
        SortKey::Tokens => {
            p.loaded.sort_by(|a, b| (b.tokens as usize * b.loads).cmp(&(a.tokens as usize * a.loads)).then(a.source.cmp(&b.source)));
            p.skills.sort_by(|a, b| {
                let t = |r: &super::measure::SkillRow| r.injected_tokens.unwrap_or(0) as usize * r.invocations;
                t(b).cmp(&t(a)).then(a.skill.cmp(&b.skill))
            });
            if let Some(s) = &mut p.sections {
                s.sort_by(|a, b| a.skill.cmp(&b.skill).then(b.tokens.cmp(&a.tokens)));
            }
        }
    }
    if let Some(n) = top {
        p.loaded.truncate(n);
        p.skills.truncate(n);
        for f in &mut p.skill_files {
            f.files.truncate(n);
        }
    }
}

/// A column-aligned table: the first column left-aligned, the rest right-aligned, except
/// trailing free-text columns from `free` on (left-aligned, not padded).
fn table(rows: &[Vec<String>], free: usize) -> String {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut w = vec![0usize; n];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    for r in rows {
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i >= free {
                    c.clone()
                } else if i == 0 {
                    format!("{c:<0$}", w[i])
                } else {
                    format!("{c:>0$}", w[i])
                }
            })
            .collect();
        out.push_str("  ");
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn counts(m: &BTreeMap<String, usize>) -> String {
    let mut v: Vec<(&String, &usize)> = m.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    v.iter().map(|(k, n)| format!("{k} ({n})")).collect::<Vec<_>>().join(", ")
}

/// The text report.
pub fn text(p: &Profile) -> String {
    let mut o = String::new();
    o.push_str(&format!(
        "profile of {}: {} sessions ({} user, {} aptitude runs{})\n",
        p.root.display(),
        p.sessions.total,
        p.sessions.user,
        p.sessions.runs,
        p.gathered.runs_from.as_deref().map(|r| format!(" via {r}")).unwrap_or_default()
    ));
    o.push_str("All numbers are counts from session logs; tokens are estimates (chars / chars_per_token).\n");

    o.push_str("\n1. Loaded steering (instructions and nested_memory attachments)\n");
    if p.loaded.is_empty() {
        o.push_str("  none\n");
    } else {
        let mut rows = vec![["source", "declared", "loaded in", "at startup", "loads", "tokens", "note"]
            .map(String::from)
            .to_vec()];
        for r in &p.loaded {
            rows.push(vec![
                r.source.clone(),
                r.declared.clone().unwrap_or_else(|| format!("({})", r.mem_type.as_deref().unwrap_or("outside repo"))),
                format!("{}/{}", r.sessions_loaded, r.sessions_total),
                r.sessions_startup.to_string(),
                r.loads.to_string(),
                r.tokens.to_string(),
                r.disagreement.as_ref().map(|d| format!("! {d}")).unwrap_or_default(),
            ]);
        }
        o.push_str(&table(&rows, 6));
    }

    o.push_str("\n2. Skills (listed = in a skill_listing; invoked = Skill tool call)\n");
    if p.skills.is_empty() {
        o.push_str("  none\n");
    } else {
        let mut rows = vec![[
            "skill", "listed", "invoked", "calls", "first", "injected", "+transitive", "then invoked",
        ]
        .map(String::from)
        .to_vec()];
        for r in &p.skills {
            let mut then = counts(&r.then_invoked);
            if !r.trigger_competitors.is_empty() {
                if !then.is_empty() {
                    then.push_str("; ");
                }
                then.push_str(&format!("trigger runs also fired: {}", counts(&r.trigger_competitors)));
            }
            rows.push(vec![
                format!("{}{}", r.skill, if r.in_repo { "" } else { " (not in repo)" }),
                r.listed_sessions.to_string(),
                r.invoked_sessions.to_string(),
                r.invocations.to_string(),
                if r.invoked_sessions == 0 { "-".into() } else { format!("{}/{}", r.invoked_first, r.invoked_sessions) },
                r.injected_tokens.map_or("-".into(), |t| t.to_string()),
                r.transitive_tokens.map_or("-".into(), |t| t.to_string()),
                then,
            ]);
        }
        o.push_str(&table(&rows, 7));
    }
    if p.other_listed > 0 {
        o.push_str(&format!("  + {} other skills listed (not in the repo), never invoked\n", p.other_listed));
    }

    o.push_str("\n3. Skill files (opened in the turn after an invocation: Read, Grep, Bash reads, Bash exec)\n");
    let mut any = false;
    for sf in &p.skill_files {
        if sf.files.is_empty() {
            continue;
        }
        any = true;
        o.push_str(&format!("  {} ({} invocations)\n", sf.skill, sf.invocations));
        let mut rows = vec![["  file", "opened", "first", "via"].map(String::from).to_vec()];
        for f in &sf.files {
            if f.opened == 0 {
                rows.push(vec![
                    format!("  {}", f.path),
                    String::new(),
                    String::new(),
                    format!("not opened in any of {} invocations", sf.invocations),
                ]);
            } else {
                rows.push(vec![
                    format!("  {}", f.path),
                    format!("{}/{}", f.opened, sf.invocations),
                    f.first_opened.to_string(),
                    counts(&f.via),
                ]);
            }
        }
        o.push_str(&table(&rows, 3));
    }
    if !any {
        o.push_str("  none\n");
    }

    if let Some(secs) = &p.sections {
        o.push_str("\n4. Sections (name matching: does a tool call in the invocation's turn mention a command, path, flag or skill the section names?)\n");
        if secs.is_empty() {
            o.push_str("  none\n");
        }
        let mut rows = vec![["section", "line", "tokens", "mentioned", "matched names"].map(String::from).to_vec()];
        for s in secs {
            rows.push(vec![
                format!("{} › {}", s.skill, s.section),
                s.line.to_string(),
                s.tokens.to_string(),
                if s.names.is_empty() { "no names".into() } else { format!("{}/{}", s.hot, s.invocations) },
                counts(&s.matched),
            ]);
        }
        if !secs.is_empty() {
            o.push_str(&table(&rows, 4));
        }
    }
    o
}
