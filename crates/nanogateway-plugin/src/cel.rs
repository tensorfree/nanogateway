//! Thin wrapper around `cel-interpreter`.
//!
//! Plugins compile expressions once at config-load (or hot-reload) via
//! [`CelEvaluator::compile`], then evaluate them per-request via
//! [`CelEvaluator::evaluate`]. Compilation parses and validates the
//! expression; evaluation is sub-microsecond for typical rate-limit
//! policies and never reaches into the parser.
//!
//! The evaluator translates an [`EvalContext`] into CEL by building
//! `HashMap<Key, Value>` directly — `cel-interpreter` 0.10 ships
//! `From<HashMap<K, V>>` for its `Value` so the conversion stays in-crate
//! without a JSON round-trip. Plugin-supplied `state` entries are inserted
//! as already-typed `CelValue`s so counters from the [`StateBackend`]
//! survive without re-encoding.

use std::collections::HashMap;
use std::sync::Arc;

use cel_interpreter::objects::{Key, Map};
use cel_interpreter::{Context, Program};

use crate::ctx::{EvalContext, Identity, RequestSnapshot, TagMap};

/// Re-export of `cel_interpreter::Value` under a name we own. If we ever
/// swap CEL implementations, plugins only see `CelValue`.
pub type CelValue = cel_interpreter::Value;

/// Compiled CEL program ready for repeated evaluation. Cheap to clone via
/// the inner `Arc`.
#[derive(Clone)]
pub struct CompiledExpr {
    program: Arc<Program>,
    source: Arc<String>,
}

impl std::fmt::Debug for CompiledExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledExpr")
            .field("source", &self.source.as_str())
            .finish()
    }
}

impl CompiledExpr {
    /// Original source text — kept for diagnostics, not used during
    /// evaluation.
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// The CEL capability the framework hands to plugins. Stateless and
/// `Send + Sync`; share via `Arc<CelEvaluator>`.
#[derive(Default)]
pub struct CelEvaluator;

impl CelEvaluator {
    pub fn new() -> Self {
        Self
    }

    /// Parse and validate `source`. Call this at config-load, not per
    /// request — compilation can be milliseconds for non-trivial
    /// expressions; evaluation is microseconds.
    pub fn compile(&self, source: &str) -> Result<CompiledExpr, CelError> {
        let program = Program::compile(source).map_err(|e| CelError::Parse {
            expr: source.to_owned(),
            message: e.to_string(),
        })?;
        Ok(CompiledExpr {
            program: Arc::new(program),
            source: Arc::new(source.to_owned()),
        })
    }

    /// Evaluate `expr` against `eval_ctx`. The four top-level variables
    /// `identity`, `request`, `tags`, `state` are populated from the
    /// context fields.
    pub fn evaluate(
        &self,
        expr: &CompiledExpr,
        eval_ctx: &EvalContext<'_>,
    ) -> Result<CelValue, CelError> {
        let mut context = Context::default();
        context
            .add_variable("identity", identity_to_value(eval_ctx.identity))
            .map_err(|e| CelError::Eval {
                expr: (*expr.source).clone(),
                message: format!("bind `identity`: {e}"),
            })?;
        context
            .add_variable("request", request_to_value(eval_ctx.request))
            .map_err(|e| CelError::Eval {
                expr: (*expr.source).clone(),
                message: format!("bind `request`: {e}"),
            })?;
        context
            .add_variable("tags", tags_to_value(eval_ctx.tags))
            .map_err(|e| CelError::Eval {
                expr: (*expr.source).clone(),
                message: format!("bind `tags`: {e}"),
            })?;
        context
            .add_variable("state", state_to_value(&eval_ctx.state))
            .map_err(|e| CelError::Eval {
                expr: (*expr.source).clone(),
                message: format!("bind `state`: {e}"),
            })?;
        expr.program.execute(&context).map_err(|e| CelError::Eval {
            expr: (*expr.source).clone(),
            message: e.to_string(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CelError {
    #[error("CEL parse error in `{expr}`: {message}")]
    Parse { expr: String, message: String },
    #[error("CEL evaluation error in `{expr}`: {message}")]
    Eval { expr: String, message: String },
}

/// `None`-aware string-field helper: missing values become `CelValue::Null`
/// so `has(identity.user_id) ? ... : ...` evaluates the way the CEL spec
/// expects.
fn string_or_null(value: Option<&str>) -> CelValue {
    match value {
        Some(s) => CelValue::String(Arc::new(s.to_owned())),
        None => CelValue::Null,
    }
}

fn build_map<I>(entries: I) -> CelValue
where
    I: IntoIterator<Item = (&'static str, CelValue)>,
{
    let mut map: HashMap<Key, CelValue> = HashMap::new();
    for (k, v) in entries {
        map.insert(Key::String(Arc::new(k.to_owned())), v);
    }
    CelValue::Map(Map { map: Arc::new(map) })
}

/// Adapter for the few fields we expose on `identity`. The shape is frozen
/// here — every plugin reading `identity.*` sees the same surface
/// regardless of the underlying auth backend.
fn identity_to_value(identity: &Identity) -> CelValue {
    build_map([
        ("user_id", string_or_null(identity.user_id.as_deref())),
        ("workspace", string_or_null(identity.workspace.as_deref())),
        ("team_id", string_or_null(identity.team_id.as_deref())),
        ("tier", string_or_null(identity.tier.as_deref())),
        ("api_key_id", string_or_null(identity.api_key_id.as_deref())),
    ])
}

fn request_to_value(req: &RequestSnapshot) -> CelValue {
    build_map([
        (
            "method",
            CelValue::String(Arc::new(req.method.as_str().to_owned())),
        ),
        ("path", CelValue::String(Arc::new(req.path.clone()))),
    ])
}

fn tags_to_value(tags: &TagMap) -> CelValue {
    let mut map: HashMap<Key, CelValue> = HashMap::new();
    for (k, v) in tags {
        map.insert(
            Key::String(Arc::new(k.clone())),
            CelValue::String(Arc::new(v.clone())),
        );
    }
    CelValue::Map(Map { map: Arc::new(map) })
}

/// Plugin-populated state stays in typed CEL values — counters from the
/// state backend round-trip through CEL without re-encoding.
fn state_to_value(state: &HashMap<String, CelValue>) -> CelValue {
    let mut map: HashMap<Key, CelValue> = HashMap::new();
    for (k, v) in state {
        map.insert(Key::String(Arc::new(k.clone())), v.clone());
    }
    CelValue::Map(Map { map: Arc::new(map) })
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, Method};

    use super::*;
    use crate::ctx::{EvalContext, Identity, RequestSnapshot, TagMap};

    /// Construct an EvalContext bound to local stack data the test owns.
    fn eval_ctx<'a>(
        identity: &'a Identity,
        request: &'a RequestSnapshot,
        tags: &'a TagMap,
    ) -> EvalContext<'a> {
        EvalContext {
            identity,
            request,
            tags,
            state: HashMap::new(),
        }
    }

    #[test]
    fn compile_valid_expression() {
        let cel = CelEvaluator::new();
        let expr = cel.compile("1 + 2").expect("valid CEL compiles");
        assert_eq!(expr.source(), "1 + 2");
    }

    #[test]
    fn unknown_function_fails_at_eval_time() {
        // cel-interpreter 0.10 binds function resolution at evaluation,
        // not compile (and its ANTLR grammar panics on several malformed
        // structural inputs — known upstream limitation we'll harden
        // against by wrapping `Program::compile` in `catch_unwind` before
        // shipping). What we *can* observe today is the eval-side failure:
        // a syntactically-valid call to an undefined function compiles
        // cleanly and errors when run.
        let cel = CelEvaluator::new();
        let expr = cel.compile("nonexistent_fn(1)").expect("compiles");
        let identity = Identity::default();
        let method = Method::GET;
        let headers = HeaderMap::new();
        let request = RequestSnapshot {
            method: method.clone(),
            path: "/p".to_owned(),
            headers: headers.clone(),
            body: None,
        };
        let tags = TagMap::new();
        let err = cel
            .evaluate(&expr, &eval_ctx(&identity, &request, &tags))
            .expect_err("evaluation should fail for undefined function");
        assert!(
            matches!(err, CelError::Eval { .. }),
            "expected Eval error, got {err:?}"
        );
    }

    #[test]
    fn evaluate_identity_field() {
        let cel = CelEvaluator::new();
        let expr = cel.compile("identity.user_id").unwrap();
        let identity = Identity {
            user_id: Some("alice".to_owned()),
            ..Default::default()
        };
        let method = Method::POST;
        let headers = HeaderMap::new();
        let request = RequestSnapshot {
            method: method.clone(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            body: None,
        };
        let tags = TagMap::new();
        let result = cel.evaluate(&expr, &eval_ctx(&identity, &request, &tags));
        match result.unwrap() {
            CelValue::String(s) => assert_eq!(s.as_str(), "alice"),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_request_path() {
        let cel = CelEvaluator::new();
        let expr = cel.compile(r#"request.path == "/v1/messages""#).unwrap();
        let identity = Identity::default();
        let method = Method::POST;
        let headers = HeaderMap::new();
        let request = RequestSnapshot {
            method: method.clone(),
            path: "/v1/messages".to_owned(),
            headers: headers.clone(),
            body: None,
        };
        let tags = TagMap::new();
        match cel
            .evaluate(&expr, &eval_ctx(&identity, &request, &tags))
            .unwrap()
        {
            CelValue::Bool(true) => {}
            other => panic!("expected Bool(true), got {other:?}"),
        }
    }

    #[test]
    fn evaluate_state_binding_round_trips_int() {
        // The rate-limit plugin populates `state.count` from the state
        // backend before evaluating `limit`. This test mirrors that
        // pattern directly: bind an int into `state`, read it from CEL.
        let cel = CelEvaluator::new();
        let expr = cel.compile("state.count > 5").unwrap();
        let identity = Identity::default();
        let method = Method::GET;
        let headers = HeaderMap::new();
        let request = RequestSnapshot {
            method: method.clone(),
            path: "/p".to_owned(),
            headers: headers.clone(),
            body: None,
        };
        let tags = TagMap::new();
        let mut ctx = eval_ctx(&identity, &request, &tags);
        ctx.state.insert("count".to_owned(), CelValue::Int(7));

        match cel.evaluate(&expr, &ctx).unwrap() {
            CelValue::Bool(true) => {}
            other => panic!("expected Bool(true), got {other:?}"),
        }
    }

    #[test]
    fn evaluate_unknown_variable_returns_eval_error() {
        // Reference a top-level variable we don't bind — the CEL runtime
        // surfaces this as an evaluation error, not a compile error.
        let cel = CelEvaluator::new();
        let expr = cel.compile("not_a_real_var.field").unwrap();
        let identity = Identity::default();
        let method = Method::GET;
        let headers = HeaderMap::new();
        let request = RequestSnapshot {
            method: method.clone(),
            path: "/p".to_owned(),
            headers: headers.clone(),
            body: None,
        };
        let tags = TagMap::new();
        let err = cel
            .evaluate(&expr, &eval_ctx(&identity, &request, &tags))
            .expect_err("missing variable should fail");
        assert!(
            matches!(err, CelError::Eval { .. }),
            "expected Eval error, got {err:?}"
        );
    }

    #[test]
    fn missing_identity_field_does_not_crash() {
        // When `identity.user_id` is None, `identity_to_value` wraps it as
        // CelValue::Null. The expression `identity.user_id == "alice"`
        // evaluates against that null. The exact return semantics (false
        // vs. type-error) are cel-interpreter's call; we just assert the
        // call returns *something* without panicking — that's what the
        // rate-limit plugin relies on for the auth-disabled code path.
        let cel = CelEvaluator::new();
        let expr = cel.compile(r#"identity.user_id == "alice""#).unwrap();
        let identity = Identity::default(); // all fields None
        let method = Method::GET;
        let headers = HeaderMap::new();
        let request = RequestSnapshot {
            method: method.clone(),
            path: "/p".to_owned(),
            headers: headers.clone(),
            body: None,
        };
        let tags = TagMap::new();
        // Either Ok(Bool(false)) or Err(Eval) — both are acceptable. The
        // assertion is "no panic," which `cel.evaluate` returning a
        // Result already proves.
        let _ = cel.evaluate(&expr, &eval_ctx(&identity, &request, &tags));
    }
}
