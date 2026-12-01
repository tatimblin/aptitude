//! `pii` (opinion, opt-in): email addresses and phone numbers in steering files.

use std::sync::OnceLock;

use regex::Regex;

use super::{is_md, params, NO_PRESET};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};

const NAME: &str = "pii";

/// Domains allowed by default: the reserved example and test domains (RFC 2606 / 6761).
const DEFAULT_DOMAINS: &[&str] = &["example.com", "example.org", "example.net", "*.example", "*.invalid", "*.test", "*.localhost"];

/// Email addresses and phone numbers in any markdown steering file (code blocks included:
/// examples are copied). Off unless enabled by name (`rules: { pii: warning }`). Params:
/// `allow_domains` (replaces the default: example.com/.org/.net, `*.example`, `*.invalid`,
/// `*.test`, `*.localhost`; `*.d` matches `d` and its subdomains), `allow_addresses`
/// (addresses or `local@*` patterns, e.g. `noreply@*`; default none) and `allow_phones`
/// (numbers as written, digits compared; default none). North American 555 numbers are
/// fictional and skipped unless `fictional_phones: true`.
pub struct Pii;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct P {
    allow_domains: Option<Vec<String>>,
    allow_addresses: Vec<String>,
    allow_phones: Vec<String>,
    /// Report North American 555 numbers too (reserved for fiction; skipped by default).
    fictional_phones: bool,
}

impl Rule for Pii {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Opinion
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn presets(&self) -> &'static [&'static str] {
        NO_PRESET
    }
    fn description(&self) -> &'static str {
        "Email addresses and phone numbers in steering, outside your allowlist"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: P = match params(ctx, NAME, Layer::Opinion) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let domains: Vec<String> = p
            .allow_domains
            .clone()
            .unwrap_or_else(|| DEFAULT_DOMAINS.iter().map(|s| s.to_string()).collect())
            .into_iter()
            .map(|d| d.to_lowercase())
            .collect();
        let phones: Vec<String> = p.allow_phones.iter().map(|s| digits(s)).collect();
        let mut out = Vec::new();
        for src in ctx.model.sources.iter().filter(|s| is_md(s)) {
            let Some(text) = super::read(ctx, &src.path) else { continue };
            for (n, line) in text.lines().enumerate() {
                let line_no = n as u32 + 1;
                for c in email().captures_iter(line) {
                    let m = c.get(0).unwrap();
                    // `git@github.com:org/repo` is a remote, not an address.
                    if line[m.end()..].starts_with(':') {
                        continue;
                    }
                    let addr = m.as_str().to_lowercase();
                    let domain = c.get(2).unwrap().as_str().to_lowercase();
                    if domains.iter().any(|d| domain_allowed(&domain, d))
                        || p.allow_addresses.iter().any(|a| address_allowed(&addr, &a.to_lowercase()))
                    {
                        continue;
                    }
                    out.push(diag(ctx, &src.path, line_no, format!("email address `{addr}`"), "allow_domains / allow_addresses"));
                }
                for m in phone().find_iter(line) {
                    let d = digits(m.as_str());
                    if phones.contains(&d) || (!p.fictional_phones && fictional(&d)) {
                        continue;
                    }
                    out.push(diag(ctx, &src.path, line_no, format!("phone number `{}`", m.as_str().trim()), "allow_phones"));
                }
            }
        }
        out
    }
}

fn diag(ctx: &Ctx, path: &std::path::Path, line: u32, what: String, param: &str) -> Diagnostic {
    let mut d = ctx.diag(NAME, Layer::Opinion, path, line, format!("{what} in steering"));
    d.item_id = ctx.model.item_at(path, line).map(|i| i.id.clone());
    d.evidence.push(format!("use a reserved example (example.com, 555-0100) or allow it: rules.{NAME}.{param}"));
    d
}

fn email() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"([A-Za-z0-9._%+-]+)@([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,})").unwrap())
}

fn phone() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:\+\d{1,3}[ .-]?)?(?:\(\d{3}\)\s?|\b\d{3}[ .-])\d{3}[ .-]\d{4}\b|\+\d{1,3}(?:[ .-]?\d){8,12}\b").unwrap()
    })
}

/// A North American number with the 555 exchange (`(415) 555-0198`, `+1 555 123 4567`),
/// which is reserved for fiction and directory use.
fn fictional(d: &str) -> bool {
    let d = d.strip_prefix('1').filter(|r| r.len() == 10).unwrap_or(d);
    d.len() == 10 && (&d[3..6] == "555" || &d[0..3] == "555")
}

fn digits(s: &str) -> String {
    s.chars().filter(char::is_ascii_digit).collect()
}

fn domain_allowed(domain: &str, pat: &str) -> bool {
    match pat.strip_prefix("*.") {
        Some(suffix) => domain == suffix || domain.ends_with(&format!(".{suffix}")),
        None => domain == pat,
    }
}

fn address_allowed(addr: &str, pat: &str) -> bool {
    match pat.strip_suffix("@*") {
        Some(local) => addr.split('@').next() == Some(local),
        None => addr == pat,
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    #[test]
    fn finds_emails_and_phones() {
        let (_b, _h, _bm, m) = two_trees(
            &[],
            &[(
                "CLAUDE.md",
                "# T\n\nCall (415) 867-5309 or mail maya.okafor82@gmail.com, not (415) 555-0198.\n\nUse ana@example.com, x@mail.test, noreply@service.com and git@github.com:o/r.\n",
            )],
        );
        let d = run(&Pii, &m, "");
        let msgs: Vec<_> = d.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            msgs,
            ["email address `maya.okafor82@gmail.com` in steering", "phone number `(415) 867-5309` in steering", "email address `noreply@service.com` in steering"],
        );
        let d = run(&Pii, &m, "allow_addresses: ['noreply@*']\nallow_phones: ['415-867-5309']\nallow_domains: [gmail.com, example.com, '*.test']");
        assert!(d.is_empty(), "{d:?}");
    }
}
