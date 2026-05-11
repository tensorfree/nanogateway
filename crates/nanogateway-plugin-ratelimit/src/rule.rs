//! Compiled rule + CEL expression bundle.
//!
//! [`CompiledRule`] is produced from a [`crate::RuleConfig`] at plugin
//! construction time: every CEL expression is parsed once and stored as
//! a [`nanogateway_plugin::CompiledExpr`] so the request hot path never
//! reaches into the CEL parser.

use std::time::Duration;

use nanogateway_plugin::{CelEvaluator, CompiledExpr};

use crate::config::{ExceededAction, RuleConfig};

#[derive(Debug, thiserror::Error)]
pub enum RuleCompileError {
    #[error("rule `{rule}` field `{field}` is invalid: {message}")]
    InvalidExpression {
        rule: String,
        field: &'static str,
        message: String,
    },
}

pub struct CompiledRule {
    pub name: String,
    pub scope_key: CompiledExpr,
    pub applies_when: Option<CompiledExpr>,
    pub window: Duration,
    pub limit: CompiledExpr,
    pub cost_function: Option<CompiledExpr>,
    pub on_exceeded: ExceededAction,
}

impl CompiledRule {
    pub fn compile(cel: &CelEvaluator, cfg: RuleConfig) -> Result<Self, RuleCompileError> {
        let scope_key =
            cel.compile(&cfg.scope_key)
                .map_err(|e| RuleCompileError::InvalidExpression {
                    rule: cfg.name.clone(),
                    field: "scope_key",
                    message: e.to_string(),
                })?;

        let applies_when = match cfg.applies_when {
            Some(src) => {
                Some(
                    cel.compile(&src)
                        .map_err(|e| RuleCompileError::InvalidExpression {
                            rule: cfg.name.clone(),
                            field: "applies_when",
                            message: e.to_string(),
                        })?,
                )
            }
            None => None,
        };

        let limit = cel
            .compile(&cfg.limit)
            .map_err(|e| RuleCompileError::InvalidExpression {
                rule: cfg.name.clone(),
                field: "limit",
                message: e.to_string(),
            })?;

        let cost_function = match cfg.cost_function {
            Some(src) => {
                Some(
                    cel.compile(&src)
                        .map_err(|e| RuleCompileError::InvalidExpression {
                            rule: cfg.name.clone(),
                            field: "cost_function",
                            message: e.to_string(),
                        })?,
                )
            }
            None => None,
        };

        Ok(Self {
            name: cfg.name,
            scope_key,
            applies_when,
            window: cfg.window,
            limit,
            cost_function,
            on_exceeded: cfg.on_exceeded,
        })
    }
}
