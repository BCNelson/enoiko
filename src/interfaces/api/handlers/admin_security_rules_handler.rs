//! Admin JSON boundary for emergency security rules. Thin: the router gates
//! on the admin role and `SecurityRulesFeedService::*_with_perms` checks the
//! caller again; every decision lives in the service.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
};
use base64::Engine as _;
use serde::Deserialize;

use crate::common::di::AppState;
use crate::infrastructure::services::security_rules::engine::OverrideState;
use crate::infrastructure::services::security_rules_feed_service::{
    SecurityRulesError, SecurityRulesStatus,
};
use crate::interfaces::api::policy_router::GatedRouter;
use crate::interfaces::{errors::AppError, middleware::auth::AuthUser};

pub fn routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/security-rules", get(get_security_rules))
        .route(
            "/security-rules/{feed}/rules/{rule_id}/override",
            put(set_rule_override).delete(clear_rule_override),
        )
        .route("/security-rules/{feed}/upload", post(upload_bundle))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverrideStateDto {
    Disabled,
    Log,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetOverrideRequest {
    pub state: OverrideStateDto,
    /// Why — required, shown in the panel and the audit log.
    pub reason: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadBundleRequest {
    /// `bundle.json`, base64-encoded so the exact signed bytes survive.
    pub bundle: String,
    /// `bundle.json.sig`, base64-encoded (DER or raw r‖s inside).
    pub signature: String,
}

#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct UploadBundleResponse {
    /// `false` when the bundle verified but this serial was already held.
    pub applied: bool,
}

fn map_error(e: SecurityRulesError) -> AppError {
    match e {
        SecurityRulesError::Denied(d) => d.into(),
        SecurityRulesError::UnknownFeed(_) | SecurityRulesError::UnknownRule(_) => {
            AppError::not_found(e.to_string())
        }
        SecurityRulesError::ReasonRequired => AppError::bad_request(e.to_string()),
        SecurityRulesError::Rejected(b) => {
            AppError::bad_request(format!("bundle rejected ({}): {b}", b.reason()))
        }
        SecurityRulesError::Database(_) => AppError::internal_error(e.to_string()),
    }
}

macro_rules! auth_or_500 {
    ($state:expr) => {
        $state
            .auth_service
            .as_ref()
            .ok_or_else(|| AppError::internal_error("Authentication unavailable"))?
    };
}

#[utoipa::path(get, path = "/api/admin/security-rules", tag = "admin",
    responses(
        (status = 200, description = "Feeds, active rules, overrides", body = SecurityRulesStatus),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required")))]
pub async fn get_security_rules(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let auth = auth_or_500!(state);
    let status = state
        .security_rules_feed
        .status_with_perms(
            caller.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
        )
        .await
        .map_err(map_error)?;
    Ok(Json(status))
}

#[utoipa::path(put, path = "/api/admin/security-rules/{feed}/rules/{rule_id}/override",
    tag = "admin", request_body = SetOverrideRequest,
    params(("feed" = String, Path), ("rule_id" = String, Path)),
    responses(
        (status = 204, description = "Override set for the rule's current revision"),
        (status = 400, description = "Reason missing"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
        (status = 404, description = "Unknown feed or rule")))]
pub async fn set_rule_override(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((feed, rule_id)): Path<(String, String)>,
    Json(req): Json<SetOverrideRequest>,
) -> Result<impl IntoResponse, AppError> {
    let auth = auth_or_500!(state);
    let override_state = match req.state {
        OverrideStateDto::Disabled => OverrideState::Disabled,
        OverrideStateDto::Log => OverrideState::Log,
    };
    state
        .security_rules_feed
        .set_override_with_perms(
            caller.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
            &feed,
            &rule_id,
            override_state,
            &req.reason,
        )
        .await
        .map_err(map_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(delete, path = "/api/admin/security-rules/{feed}/rules/{rule_id}/override",
    tag = "admin",
    params(("feed" = String, Path), ("rule_id" = String, Path)),
    responses(
        (status = 204, description = "Override removed (or there was none)"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
        (status = 404, description = "Unknown feed")))]
pub async fn clear_rule_override(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path((feed, rule_id)): Path<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    let auth = auth_or_500!(state);
    state
        .security_rules_feed
        .clear_override_with_perms(
            caller.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
            &feed,
            &rule_id,
        )
        .await
        .map_err(map_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, path = "/api/admin/security-rules/{feed}/upload", tag = "admin",
    request_body = UploadBundleRequest,
    params(("feed" = String, Path)),
    responses(
        (status = 200, description = "Bundle verified; `applied` is false if it was already current", body = UploadBundleResponse),
        (status = 400, description = "Bundle rejected (bad signature, serial regression, …)"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
        (status = 404, description = "Unknown feed")))]
pub async fn upload_bundle(
    State(state): State<Arc<AppState>>,
    caller: AuthUser,
    Path(feed): Path<String>,
    Json(req): Json<UploadBundleRequest>,
) -> Result<impl IntoResponse, AppError> {
    let auth = auth_or_500!(state);
    let b64 = base64::engine::general_purpose::STANDARD;
    let bundle = b64
        .decode(req.bundle.trim())
        .map_err(|_| AppError::bad_request("`bundle` is not valid base64"))?;
    let signature = b64
        .decode(req.signature.trim())
        .map_err(|_| AppError::bad_request("`signature` is not valid base64"))?;
    let applied = state
        .security_rules_feed
        .upload_with_perms(
            caller.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
            &feed,
            bundle,
            signature,
        )
        .await
        .map_err(map_error)?;
    Ok(Json(UploadBundleResponse { applied }))
}
