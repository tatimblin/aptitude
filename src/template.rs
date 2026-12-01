//! Date-relative placeholders for fixtures and prompts (`template:` in a test file).
//!
//! A test that depends on "recent" dates goes stale as real time passes. With templating on,
//! aptitude renders these placeholders when it copies the fixture into the workspace, and in
//! the prompt:
//!
//! | Placeholder | Renders as (UTC) |
//! |---|---|
//! | `{{today}}` | `2026-11-30` |
//! | `{{today-3d}}`, `{{today+2w}}` | the date 3 days earlier, 2 weeks later |
//! | `{{now}}`, `{{now-6h}}` | `2026-11-30T16:54:07Z` |
//! | `{{today-3d\|%d %b %Y}}` | `27 Nov 2026` (strftime subset, see [`format`]) |
//!
//! Offsets take `d` (days), `w` (weeks) and `h` (hours). Anything else between `{{` and `}}`
//! (an unknown name, unit or format directive) is left untouched, so other template syntax
//! in a fixture survives.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;

/// Seconds since the Unix epoch, now.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Render every known placeholder in `text` against the time `now` (epoch seconds, UTC).
pub fn render(text: &str, now: i64) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let inner = &after[..end];
                match placeholder(inner, now) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push_str("{{");
                        out.push_str(inner);
                        out.push_str("}}");
                    }
                }
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// The value of one placeholder body (between the braces), or `None` if it is not ours.
fn placeholder(inner: &str, now: i64) -> Option<String> {
    let (expr, fmt) = match inner.split_once('|') {
        Some((e, f)) => (e.trim(), Some(f)),
        None => (inner.trim(), None),
    };
    let (base, offset) = match expr.find(['+', '-']) {
        Some(i) => (expr[..i].trim(), Some(expr[i..].trim())),
        None => (expr, None),
    };
    let default_fmt = match base {
        "today" => "%Y-%m-%d",
        "now" => "%Y-%m-%dT%H:%M:%SZ",
        _ => return None,
    };
    let delta = match offset {
        None => 0,
        Some(o) => parse_offset(o)?,
    };
    format(now + delta, fmt.unwrap_or(default_fmt))
}

/// `+3d`, `-2w`, `-6h` in seconds.
fn parse_offset(o: &str) -> Option<i64> {
    let sign = match o.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = o[1..].trim();
    let unit_at = body.find(|c: char| !c.is_ascii_digit())?;
    let n: i64 = body[..unit_at].parse().ok()?;
    let unit = match &body[unit_at..] {
        "d" => 86_400,
        "w" => 7 * 86_400,
        "h" => 3_600,
        _ => return None,
    };
    Some(sign * n.checked_mul(unit)?)
}

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September",
    "October", "November", "December",
];
const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

/// Format epoch seconds (UTC) with a strftime subset: `%Y %y %m %d %e %H %M %S %j %b %B %a %A
/// %F %T %s %%`. `None` for any other directive.
pub fn format(secs: i64, fmt: &str) -> Option<String> {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (tod / 3600, tod % 3600 / 60, tod % 60);
    let yday = days - days_from_civil(y, 1, 1) + 1;
    let wday = (days + 3).rem_euclid(7) as usize; // 1970-01-01 was a Thursday (index 3)
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let s = match chars.next()? {
            'Y' => format!("{y:04}"),
            'y' => format!("{:02}", y.rem_euclid(100)),
            'm' => format!("{m:02}"),
            'd' => format!("{d:02}"),
            'e' => format!("{d:>2}"),
            'H' => format!("{hh:02}"),
            'M' => format!("{mm:02}"),
            'S' => format!("{ss:02}"),
            'j' => format!("{yday:03}"),
            'b' => MONTHS[(m - 1) as usize][..3].to_string(),
            'B' => MONTHS[(m - 1) as usize].to_string(),
            'a' => WEEKDAYS[wday][..3].to_string(),
            'A' => WEEKDAYS[wday].to_string(),
            'F' => format!("{y:04}-{m:02}-{d:02}"),
            'T' => format!("{hh:02}:{mm:02}:{ss:02}"),
            's' => secs.to_string(),
            '%' => "%".to_string(),
            _ => return None,
        };
        out.push_str(&s);
    }
    Some(out)
}

/// (year, month, day) of a day count since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Day count since 1970-01-01 of a civil date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Render placeholders in the text files under `root` (skipping `.git`), and in file names
/// (`log/{{today-3d}}.md` becomes `log/2026-11-27.md`). With `files`, only paths (relative to
/// `root`, before renaming) matching one of those globs are rendered. Files that are not
/// UTF-8 keep their content but are still renamed. Returns how many files changed.
pub fn render_tree(root: &Path, files: Option<&[String]>, now: i64) -> anyhow::Result<usize> {
    let patterns = match files {
        Some(globs) => Some(
            globs
                .iter()
                .map(|g| glob::Pattern::new(g).with_context(|| format!("invalid `template:` glob '{g}'")))
                .collect::<anyhow::Result<Vec<_>>>()?,
        ),
        None => None,
    };
    let opts = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    let mut changed = 0;
    let mut renames = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git");
    for entry in walker {
        let entry = entry.context("Failed to walk workspace")?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        let rel_s = rel.to_string_lossy();
        if let Some(ps) = &patterns {
            if !ps.iter().any(|p| p.matches_with(&rel_s, opts)) {
                continue;
            }
        }
        if let Some(name) = entry.file_name().to_str().filter(|n| n.contains("{{")) {
            let new_name = render(name, now);
            if new_name != name && !new_name.contains('/') {
                renames.push((entry.path().to_path_buf(), entry.path().with_file_name(new_name)));
            }
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        if !text.contains("{{") {
            continue;
        }
        let rendered = render(&text, now);
        if rendered != text {
            std::fs::write(entry.path(), rendered)
                .with_context(|| format!("Failed to write {}", entry.path().display()))?;
            changed += 1;
        }
    }
    for (from, to) in renames {
        if to.exists() {
            anyhow::bail!("template: renaming {} would overwrite {}", from.display(), to.display());
        }
        std::fs::rename(&from, &to)
            .with_context(|| format!("Failed to rename {}", from.display()))?;
        changed += 1;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-30T16:54:07Z, a Monday.
    const NOW: i64 = 1_796_057_647;

    #[test]
    fn fixed_clock_is_what_the_tests_assume() {
        assert_eq!(format(NOW, "%F %T %A").unwrap(), "2026-11-30 16:54:07 Monday");
    }

    #[test]
    fn renders_dates_and_offsets() {
        assert_eq!(render("{{today}}", NOW), "2026-11-30");
        assert_eq!(render("{{ today }}", NOW), "2026-11-30");
        assert_eq!(render("{{today-3d}}", NOW), "2026-11-27");
        assert_eq!(render("{{today+2w}}", NOW), "2026-12-14");
        assert_eq!(render("{{today+1d}}", NOW), "2026-12-01");
        assert_eq!(render("{{today-365d}}", NOW), "2025-11-30");
        assert_eq!(render("{{now}}", NOW), "2026-11-30T16:54:07Z");
        assert_eq!(render("{{now-17h}}", NOW), "2026-11-29T23:54:07Z");
        assert_eq!(render("from {{today-7d}} to {{today}}.", NOW), "from 2026-11-23 to 2026-11-30.");
    }

    #[test]
    fn renders_formats() {
        assert_eq!(render("{{today-3d|%Y-%m-%d}}", NOW), "2026-11-27");
        assert_eq!(render("{{today-3d|%d %b %Y}}", NOW), "27 Nov 2026");
        assert_eq!(render("{{today|%a, %e %B %y}}", NOW), "Mon, 30 November 26");
        assert_eq!(render("{{today|%j}}", NOW), "334");
        assert_eq!(render("{{now|%H:%M}}", NOW), "16:54");
        assert_eq!(render("{{today|100%%}}", NOW), "100%");
    }

    #[test]
    fn leaves_unknown_placeholders_untouched() {
        for s in [
            "{{name}}",
            "{{ user.email }}",
            "{{today-3x}}",
            "{{today-d}}",
            "{{today*2d}}",
            "{{today|%Q}}",
            "{{todayish}}",
            "{{}}",
            "{{today",
            "a }} b",
            "${{ secrets.TOKEN }}",
        ] {
            assert_eq!(render(s, NOW), s);
        }
        assert_eq!(render("{{x}} {{today}} {{y", NOW), "{{x}} 2026-11-30 {{y");
    }

    #[test]
    fn calendar_math_round_trips() {
        for days in [-1, 0, 59, 365, 10_957, 20_000, 20_422] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(format(0, "%F %A").unwrap(), "1970-01-01 Thursday");
        // Leap day.
        assert_eq!(format(951_782_400, "%F").unwrap(), "2000-02-29");
    }

    #[test]
    fn render_tree_renders_text_files_and_respects_globs() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        std::fs::create_dir_all(r.join("logs")).unwrap();
        std::fs::create_dir_all(r.join(".git")).unwrap();
        std::fs::write(r.join("logs/a.log"), "{{today-1d}} mail rule").unwrap();
        std::fs::write(r.join("README.md"), "on {{today}}; {{keep}}").unwrap();
        std::fs::write(r.join(".git/HEAD"), "{{today}}").unwrap();
        std::fs::write(r.join("bin.dat"), [0xff, 0xfe, b'{', b'{']).unwrap();

        assert_eq!(render_tree(r, Some(&["logs/**".to_string()]), NOW).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(r.join("logs/a.log")).unwrap(), "2026-11-29 mail rule");
        assert!(std::fs::read_to_string(r.join("README.md")).unwrap().contains("{{today}}"));

        assert_eq!(render_tree(r, None, NOW).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(r.join("README.md")).unwrap(), "on 2026-11-30; {{keep}}");
        assert_eq!(std::fs::read_to_string(r.join(".git/HEAD")).unwrap(), "{{today}}");
        assert_eq!(std::fs::read(r.join("bin.dat")).unwrap(), [0xff, 0xfe, b'{', b'{']);

        assert!(render_tree(r, Some(&["[".to_string()]), NOW).is_err());
    }

    #[test]
    fn render_tree_renames_dated_file_names() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("log")).unwrap();
        std::fs::write(d.path().join("log/{{today-3d}}.md"), "on {{today-3d}}").unwrap();
        render_tree(d.path(), None, NOW).unwrap();
        let p = d.path().join("log/2026-11-27.md");
        assert_eq!(std::fs::read_to_string(p).unwrap(), "on 2026-11-27");
        assert!(!d.path().join("log/{{today-3d}}.md").exists());
    }
}
