//! Built-in lint rules.

use super::diagnostic::Rule;

/// Every built-in rule. The R agent registers built-in rules here (one module per rule
/// under `src/lint/rules/`, each pushed into this vec).
pub fn builtin() -> Vec<Box<dyn Rule>> {
    vec![]
}
