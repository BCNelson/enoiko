//! Global request filter for emergency security rules.
//!
//! Layered in `main.rs` just inside `TraceLayer`, so it runs after
//! request-id and trace (block lines carry `request_id` and `client_ip`
//! from the span) and before routing and every auth layer — a bypass in
//! auth can't skip a `pre_auth` rule. Every surface (REST, WebDAV,
//! CalDAV, CardDAV, Nextcloud, WOPI, `/api/rt/ws`) is merged before it.
//!
//! ## Cost model
//!
//! Normal operation has no active rules: one `ArcSwap` load and one
//! length check, then `next.run`. With rules active, the request view is
//! built from only the inputs some rule declared, and each rule is
//! bounded by the engine's iteration budget and deadline.
//!
//! The request body is never read in v1.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::common::di::AppState;
use crate::infrastructure::services::security_rules::request::RequestView;
use crate::interfaces::middleware::trusted_proxy;

pub async fn security_rules_layer(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let set = state.security_rules.load();
    if set.is_empty() {
        return next.run(req).await;
    }

    let view = Arc::new(RequestView::build(
        set.inputs(),
        req.method(),
        req.uri(),
        req.headers(),
        || trusted_proxy::client_ip(&req, false),
    ));
    let started = std::time::Instant::now();
    let eval = set.evaluate(Arc::clone(&view));
    metrics::histogram!("oxicloud_security_rule_eval_seconds")
        .record(started.elapsed().as_secs_f64());

    // Method and path only — never header values or body content, which
    // may hold credentials or file contents.
    let method = req.method().as_str();
    let path = req.uri().path();

    for (rule, error) in &eval.errors {
        metrics::counter!(
            "oxicloud_security_rule_eval_errors_total",
            "feed" => rule.key.feed.clone(), "rule" => rule.key.id.clone()
        )
        .increment(1);
        tracing::warn!(
            target: "audit",
            event = "security_rule.eval_error",
            reason = %rule.key,
            error = %error,
            method = %method,
            path = %path,
            "⚠️ emergency security rule failed to evaluate; treated as no match"
        );
    }
    for rule in &eval.logged {
        metrics::counter!(
            "oxicloud_security_rule_matches_total",
            "feed" => rule.key.feed.clone(), "rule" => rule.key.id.clone(), "mode" => "log"
        )
        .increment(1);
        tracing::info!(
            target: "audit",
            event = "security_rule.matched",
            reason = %rule.key,
            method = %method,
            path = %path,
            "👮🏻‍♂️ request matched emergency security rule (log mode)"
        );
    }
    if let Some(rule) = eval.blocked_by {
        metrics::counter!(
            "oxicloud_security_rule_matches_total",
            "feed" => rule.key.feed.clone(), "rule" => rule.key.id.clone(), "mode" => "block"
        )
        .increment(1);
        tracing::info!(
            target: "audit",
            event = "security_rule.blocked",
            reason = %rule.key,
            method = %method,
            path = %path,
            "👮🏻‍♂️ request blocked by emergency security rule"
        );
        let request_id = req
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        return blocked_response(&rule.key.public_id(), &request_id);
    }

    drop(eval);
    drop(set);
    next.run(req).await
}

/// Fixed 403 body. The rule id is public anyway (rules are published), and
/// naming it helps an admin who receives a support ticket.
fn blocked_response(rule: &str, request_id: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "error": "blocked_by_security_rule",
            "rule": rule,
            "request_id": request_id,
        })),
    )
        .into_response()
}
