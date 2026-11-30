//! Built-in presets (`aptitude:facts`, `aptitude:suggested`) usable in `extends:`.
//!
//! A preset is just a name; a built-in rule joins a preset by listing it in
//! [`Rule::presets`]. Expanding a preset enables every such rule at its default severity.

use std::sync::Arc;

use super::diagnostic::Rule;

/// Fact and threshold rules: on by default (PRD section 6.2).
pub const FACTS: &str = "aptitude:facts";
/// Opt-in opinion rules suggested by aptitude.
pub const SUGGESTED: &str = "aptitude:suggested";
/// Every preset name aptitude knows.
pub const ALL: &[&str] = &[FACTS, SUGGESTED];

/// True if `entry` (an `extends:` value) names a preset rather than a file.
pub fn is_preset(entry: &str) -> bool {
    entry.starts_with("aptitude:")
}

/// The rules of `rules` that join preset `name`, in input order. `None` if `name` is not a
/// known preset.
pub fn expand(name: &str, rules: &[Arc<dyn Rule>]) -> Option<Vec<Arc<dyn Rule>>> {
    if !ALL.contains(&name) {
        return None;
    }
    Some(rules.iter().filter(|r| r.presets().contains(&name)).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::engine::tests::Fake;

    #[test]
    fn expands_by_membership() {
        let rules: Vec<Arc<dyn Rule>> = vec![
            Arc::new(Fake::new("a", &[FACTS])),
            Arc::new(Fake::new("b", &[SUGGESTED])),
            Arc::new(Fake::new("c", &[FACTS, SUGGESTED])),
        ];
        let names = |v: Vec<Arc<dyn Rule>>| v.iter().map(|r| r.name()).collect::<Vec<_>>();
        assert_eq!(names(expand(FACTS, &rules).unwrap()), ["a", "c"]);
        assert_eq!(names(expand(SUGGESTED, &rules).unwrap()), ["b", "c"]);
        assert!(expand("aptitude:nope", &rules).is_none());
        assert!(is_preset("aptitude:facts") && !is_preset("./x.yaml"));
    }
}
