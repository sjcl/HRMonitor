use axum::Extension;
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::{IntoResponse, Response};
use common::time::unix_now_secs;
use std::sync::Arc;

use common::error::AppError;
use common::visibility::values::{GROUP_DEFAULT, PRIVATE};

use common::auth::AuthenticatedUser;

use crate::AppState;
use crate::models::{HeartRateProfile, SelfUser, UpdateUserRequest, UserRow};
use common::access::ViewableUserId;
use common::messages::PermissionChangeEvent;

pub const SELECT_USER_BY_ID: &str = "SELECT u.id, u.display_name, u.timezone,
            a.provider_image as avatar_url,
            u.heart_rate_visibility, u.hr_zone_labels, u.hr_zone_thresholds
     FROM users u
     LEFT JOIN accounts a ON a.user_id = u.id AND a.provider = 'discord'
     WHERE u.id = $1";

/// `$1`–`$3` are COALESCEd (NULL = keep). The zones are nullable on purpose
/// (NULL = defaults), so `$6` says whether to write `$7` / `$8` at all.
pub const UPDATE_USER_SQL: &str = "UPDATE users SET
            display_name = COALESCE($1, display_name),
            timezone = COALESCE($2, timezone),
            heart_rate_visibility = COALESCE($3, heart_rate_visibility),
            hr_zone_labels = CASE WHEN $6 THEN $7 ELSE hr_zone_labels END,
            hr_zone_thresholds = CASE WHEN $6 THEN $8 ELSE hr_zone_thresholds END,
            updated_at = to_timestamp($4)
     WHERE id = $5";

const VALID_VISIBILITIES: &[&str] = &[GROUP_DEFAULT, PRIVATE];

pub async fn get_self_user(
    State(state): State<Arc<AppState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
) -> Result<Json<SelfUser>, AppError> {
    let row: UserRow = sqlx::query_as(SELECT_USER_BY_ID)
        .bind(&auth_user.id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;

    Ok(Json(SelfUser::from(row)))
}

pub async fn get_heart_rate_profile(
    State(state): State<Arc<AppState>>,
    ViewableUserId(id): ViewableUserId,
) -> Result<Json<HeartRateProfile>, AppError> {
    let row: UserRow = sqlx::query_as(SELECT_USER_BY_ID)
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("User not found".into()))?;

    Ok(Json(HeartRateProfile::from(row)))
}

pub async fn update_user(
    State(state): State<Arc<AppState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    body: Result<Json<UpdateUserRequest>, JsonRejection>,
) -> Result<Response, AppError> {
    // A body that parses but has the wrong types (e.g. a fractional
    // threshold) is a 400 like every other invalid value, not axum's 422.
    // Content-Type / size rejections keep their own status.
    let Json(body) = match body {
        Ok(b) => b,
        Err(r @ (JsonRejection::JsonDataError(_) | JsonRejection::JsonSyntaxError(_))) => {
            return Err(AppError::BadRequest(r.body_text()));
        }
        Err(r) => return Ok(r.into_response()),
    };
    let id = auth_user.id.clone();

    let display_name = body
        .display_name
        .as_deref()
        .map(|s| crate::validation::validate_required_name(s, "display_name"))
        .transpose()?;

    let timezone = body
        .timezone
        .as_deref()
        .map(|s| crate::validation::validate_timezone(s).map(str::to_string))
        .transpose()?;

    if let Some(ref vis) = body.heart_rate_visibility
        && !VALID_VISIBILITIES.contains(&vis.as_str())
    {
        return Err(AppError::BadRequest(
            "heart_rate_visibility must be one of: group_default, private".into(),
        ));
    }

    // None = leave as is; Some(None) = back to defaults (both columns NULL).
    let zones = body
        .heart_rate_zones
        .as_ref()
        .map(|z| {
            z.as_ref()
                .map(crate::validation::validate_heart_rate_zones)
                .transpose()
        })
        .transpose()?;
    let set_zones = zones.is_some();
    let (zone_labels, zone_thresholds) = match zones.flatten() {
        Some(z) => (Some(z.labels), Some(z.thresholds)),
        None => (None, None),
    };

    let now = unix_now_secs();

    let result = sqlx::query(UPDATE_USER_SQL)
        .bind(&display_name)
        .bind(&timezone)
        .bind(&body.heart_rate_visibility)
        .bind(now)
        .bind(&id)
        .bind(set_zones)
        .bind(&zone_labels)
        .bind(&zone_thresholds)
        .execute(&state.db)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("User not found".into()));
    }

    // Published even when the value did not actually change: telling the two
    // apart would cost a read, and a redundant event only costs ws-gateway a
    // re-check.
    if body.heart_rate_visibility.is_some() {
        super::utils::publish_perm_changed(
            &state.nats,
            PermissionChangeEvent::UserVisibilityChanged {
                user_id: id.clone(),
            },
        )
        .await;
    }

    let row: UserRow = sqlx::query_as(SELECT_USER_BY_ID)
        .bind(&id)
        .fetch_one(&state.db)
        .await?;

    Ok(Json(SelfUser::from(row)).into_response())
}
