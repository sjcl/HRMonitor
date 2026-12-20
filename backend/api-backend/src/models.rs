use common::pulsoid_state::ConnectionState;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

// --- DB rows ---

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: String,
    pub display_name: String,
    pub timezone: String,
    pub avatar_url: Option<String>,
    pub heart_rate_visibility: String,
    pub hr_zone_labels: Option<Vec<String>>,
    pub hr_zone_thresholds: Option<Vec<i32>>,
}

/// 心拍ゾーンの名前としきい値 (ユーザー設定)。
///
/// `labels` は低い方から 4 つ、`thresholds` はその間の境界 3 つ (BPM、狭義単調増加)。
/// `labels[i]` は `thresholds[i-1] <= bpm < thresholds[i]`。API では未設定 = `null`
/// (既定値はフロントエンドが持つ)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartRateZones {
    pub labels: Vec<String>,
    pub thresholds: Vec<i32>,
}

impl HeartRateZones {
    /// The two columns move together (DB CHECK); anything else reads as unset.
    pub fn from_columns(labels: Option<Vec<String>>, thresholds: Option<Vec<i32>>) -> Option<Self> {
        match (labels, thresholds) {
            (Some(labels), Some(thresholds)) => Some(Self { labels, thresholds }),
            _ => None,
        }
    }
}

/// 自分の設定取得・更新用
#[derive(Debug, Serialize)]
pub struct SelfUser {
    pub id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub timezone: String,
    pub heart_rate_visibility: String,
    pub heart_rate_zones: Option<HeartRateZones>,
}

impl From<UserRow> for SelfUser {
    fn from(r: UserRow) -> Self {
        Self {
            id: r.id,
            display_name: r.display_name,
            avatar_url: r.avatar_url,
            timezone: r.timezone,
            heart_rate_visibility: r.heart_rate_visibility,
            heart_rate_zones: HeartRateZones::from_columns(r.hr_zone_labels, r.hr_zone_thresholds),
        }
    }
}

/// 心拍詳細画面用（閲覧権限がある相手のメタ情報）
#[derive(Debug, Serialize)]
pub struct HeartRateProfile {
    pub id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub timezone: String,
    /// 本人が設定したゾーン。他人のグラフも本人の基準で色分けする
    pub heart_rate_zones: Option<HeartRateZones>,
}

impl From<UserRow> for HeartRateProfile {
    fn from(r: UserRow) -> Self {
        Self {
            id: r.id,
            display_name: r.display_name,
            avatar_url: r.avatar_url,
            timezone: r.timezone,
            heart_rate_zones: HeartRateZones::from_columns(r.hr_zone_labels, r.hr_zone_thresholds),
        }
    }
}

#[derive(Debug, FromRow, Serialize)]
#[allow(dead_code)]
pub struct HeartRateRecord {
    pub id: i64,
    pub user_id: String,
    pub recorded_at: i64,
    pub bpm: i32,
    pub received_at: i64,
}

// --- Request DTOs ---

#[derive(Debug, Deserialize)]
pub struct UpdateUserRequest {
    pub display_name: Option<String>,
    pub timezone: Option<String>,
    pub heart_rate_visibility: Option<String>,
    /// 省略 = 変更しない、`null` = 既定値に戻す、オブジェクト = 設定
    #[serde(default, deserialize_with = "present")]
    pub heart_rate_zones: Option<Option<HeartRateZones>>,
}

/// Tells an absent field (`None`, via `#[serde(default)]`) from an explicit
/// `null` (`Some(None)`).
fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct HeartRateQuery {
    pub period: String,
    /// Right edge of the window, Unix seconds. Absent = now (live). A future
    /// value is clamped to now; zero or negative is a 400.
    pub to: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct HeartRateByDateQuery {
    pub date: String,
}

#[derive(Debug, Deserialize)]
pub struct DailyStatsQuery {
    pub date: String,
}

// --- Response DTOs ---

#[derive(Debug, Serialize)]
pub struct PulsoidTokenResponse {
    pub source: String,
    pub connection_state: ConnectionState,
    pub state_updated_at: i64,
    pub last_connected_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SetManualTokenRequest {
    pub access_token: String,
}

#[derive(Debug, FromRow, Serialize)]
pub struct HeartRateResponse {
    pub bpm: i32,
    pub timestamp: i64,
}

#[derive(Debug, FromRow, Serialize)]
pub struct DailyStatsResponse {
    pub day: String,
    pub avg_bpm: f64,
    pub min_bpm: i32,
    pub max_bpm: i32,
    pub count: i64,
}

#[derive(Debug, FromRow, Serialize)]
pub struct MinuteStatsResponse {
    pub timestamp: i64,
    pub avg_bpm: f64,
    pub min_bpm: i32,
    pub max_bpm: i32,
    pub sample_count: i64,
}

// --- Group DTOs ---

#[derive(Debug, Deserialize)]
pub struct CreateGroupRequest {
    pub name: Option<String>,
    pub invite_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateGroupRequest {
    pub name: Option<String>,
    pub invite_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateMembershipRequest {
    pub sharing: bool,
}

#[derive(Debug, Deserialize)]
pub struct AcceptInviteRequest {
    #[serde(default = "default_sharing")]
    pub sharing: bool,
}

fn default_sharing() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct CreateInviteRequest {
    pub expires_in_hours: Option<i64>,
    pub max_uses: Option<i32>,
    pub target_user_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct GroupMemberPreview {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct GroupListItem {
    pub id: String,
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub member_count: i64,
    pub my_sharing: bool,
    pub my_role: String,
    pub invite_policy: String,
    pub member_previews: Vec<GroupMemberPreview>,
    pub created_at: i64,
}

#[derive(Debug, Serialize)]
pub struct GroupDetail {
    pub id: String,
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub invite_policy: String,
    pub my_sharing: bool,
    pub my_role: String,
    pub members: Vec<GroupMemberInfo>,
    pub created_at: i64,
}

#[derive(Debug, Serialize)]
pub struct GroupMemberInfo {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub role: String,
    pub sharing: bool,
    pub heart_rate_zones: Option<HeartRateZones>,
}

#[derive(Debug, Serialize)]
pub struct InviteListItem {
    pub id: String,
    pub created_by: String,
    pub created_by_name: String,
    pub expires_at: i64,
    pub max_uses: Option<i32>,
    pub use_count: i32,
    pub created_at: i64,
}

/// Response of `GET /api/invites/{token}`.
///
/// Only returned when the caller may see the group: the invite is usable by
/// them, or they are already an active member. Otherwise the handler answers
/// with an error status (410 for revoked / expired / exhausted, 403 for an
/// invite addressed to someone else) and discloses nothing about the group.
#[derive(Debug, Serialize)]
pub struct InviteInfo {
    pub group_id: String,
    pub group_name: Option<String>,
    pub group_display_name: Option<String>,
    pub inviter_name: String,
    pub expires_at: i64,
    pub already_member: bool,
}

#[derive(Debug, Serialize)]
pub struct CreateInviteResponse {
    pub id: String,
    pub token: String,
    pub expires_at: i64,
}

#[derive(Debug, Serialize)]
pub struct AcceptInviteResponse {
    pub group_id: String,
}

// --- Group heart rate DTOs ---

#[derive(Debug, FromRow, Serialize)]
pub struct GroupHeartRateResponse {
    pub user_id: String,
    pub bpm: i32,
    pub timestamp: i64,
}

#[derive(Debug, FromRow, Serialize)]
pub struct GroupMinuteStatsResponse {
    pub user_id: String,
    pub timestamp: i64,
    pub avg_bpm: f64,
    pub min_bpm: i32,
    pub max_bpm: i32,
    pub sample_count: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_request_tells_absent_from_null() {
        let absent: UpdateUserRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.heart_rate_zones, None);

        let null: UpdateUserRequest =
            serde_json::from_str(r#"{"heart_rate_zones": null}"#).unwrap();
        assert_eq!(null.heart_rate_zones, Some(None));

        let set: UpdateUserRequest = serde_json::from_str(
            r#"{"heart_rate_zones": {"labels": ["a","b","c","d"], "thresholds": [70,100,140]}}"#,
        )
        .unwrap();
        assert_eq!(
            set.heart_rate_zones,
            Some(Some(HeartRateZones {
                labels: vec!["a".into(), "b".into(), "c".into(), "d".into()],
                thresholds: vec![70, 100, 140],
            }))
        );
    }
}
