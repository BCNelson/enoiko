//! `GET /api/principals/{id}`: who an author id is, a user or a plugin.
//!
//! The rule is in [`PrincipalService`]; this handler authenticates, throttles
//! and passes the caller in (AGENTS.md § Authorization). It shares the
//! per-caller limiter of `GET /api/users/{id}`: for a user id it answers the
//! same question, so it must not be a second, unthrottled way to iterate
//! ids.
//!
//! [`PrincipalService`]: crate::application::services::principal_service::PrincipalService

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;
use uuid::Uuid;

use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, get};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

/// Mounted at `/api/principals` by `routes.rs`.
pub fn principal_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/{id}", get(get_principal))
}

#[utoipa::path(
    get,
    path = "/api/principals/{id}",
    params(("id" = String, Path, description = "An author id: `created_by`, `updated_by` or `content_modified_by`")),
    responses(
        (status = 200, body = crate::application::dtos::principal_dto::PrincipalDto, description = "A user the caller can see, or a plugin"),
        (status = 404, description = "No such principal OR caller has no visibility (anti-enumeration: indistinguishable)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 429, description = "Per-caller rate limit exceeded", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "users",
)]
pub async fn get_principal(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, AppError> {
    let caller_id = auth_user.id;
    if let Err(()) = state
        .user_profile_rate_limiter
        .check_and_increment(&caller_id.to_string())
    {
        return Err(AppError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many user lookups; please retry shortly",
            "RateLimited",
        ));
    }
    let svc = state
        .principals()
        .ok_or_else(|| AppError::internal_error("Principal lookup not available"))?;
    let pool = state
        .db_pool
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Database pool not available"))?;
    let dto = svc
        .get_principal_with_perms(
            caller_id,
            id,
            state.core.config.features.expose_system_users,
            pool,
        )
        .await
        .map_err(AppError::from)?;
    Ok(Json(dto))
}
