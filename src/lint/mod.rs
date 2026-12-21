//! `aptitude lint`: rules over the [`crate::steering::SteeringModel`] that produce
//! [`diagnostic::Diagnostic`]s. See `docs/internal/design/steering-lint.md` section 6.

pub mod baseline;
pub mod config;
pub mod diagnostic;
pub mod diff;
pub mod engine;
pub mod ignore;
pub mod output;
pub mod presets;
pub mod rules;
pub mod script_rule;
pub mod yaml_rule;

pub use config::LintConfig;
pub use diagnostic::{Ctx, Diagnostic, Layer, Rule, RuleConfig, Severity};
pub use engine::{lint, lint_against, LintResult, ResolvedRule};
