//! `aptitude lint`: rules over the [`crate::steering::SteeringModel`] that produce
//! [`diagnostic::Diagnostic`]s. See `docs/design/steering-lint.md` section 6.

pub mod config;
pub mod diagnostic;
pub mod rules;

pub use config::{BudgetConfig, LintConfig, PruneConfig, TriggerConfig};
pub use diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, RuleConfig, Severity};
