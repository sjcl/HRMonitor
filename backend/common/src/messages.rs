use serde::{Deserialize, Serialize};

pub mod subjects {
    /// Prefix of the per-user heart-rate subjects. Never published or
    /// subscribed to bare: use [`hr_received_for`].
    pub const HR_RECEIVED_PREFIX: &str = "hr.received";
    pub const CONNECTION_CHANGED: &str = "pulsoid.connection.changed";
    /// api-backend → ws-gateway: something that decides who may watch whose
    /// heart rate has changed. A hint only — ws-gateway re-reads the DB.
    pub const PERM_CHANGED: &str = "perm.changed";

    /// `hr.received.<user_id>`: one subject per user, so ws-gateway subscribes
    /// only to the users some socket is watching and the NATS server drops
    /// everyone else's updates instead of delivering them to be discarded.
    ///
    /// Errors if `user_id` is not a single valid subject token (see
    /// [`is_valid_token`]): a `.` would publish into another user's subject
    /// hierarchy and `*` / `>` would turn a subscription into a wildcard.
    pub fn hr_received_for(user_id: &str) -> Result<String, InvalidSubjectToken> {
        if !is_valid_token(user_id) {
            return Err(InvalidSubjectToken);
        }
        Ok(format!("{HR_RECEIVED_PREFIX}.{user_id}"))
    }

    /// Whether `token` can stand as one NATS subject token: non-empty, no
    /// `.` (separator), no `*` / `>` (wildcards), no whitespace or control
    /// characters (the protocol splits on whitespace).
    pub fn is_valid_token(token: &str) -> bool {
        !token.is_empty()
            && !token
                .chars()
                .any(|c| matches!(c, '.' | '*' | '>') || c.is_whitespace() || c.is_control())
    }

    /// A string that cannot be used as a NATS subject token.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct InvalidSubjectToken;

    impl std::fmt::Display for InvalidSubjectToken {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("not a valid NATS subject token")
        }
    }

    impl std::error::Error for InvalidSubjectToken {}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeartRateReceived {
    pub user_id: String,
    pub bpm: i32,
    pub recorded_at: i64,
    pub received_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionChangeCommand {
    pub user_id: String,
}

impl ConnectionChangeCommand {
    pub fn payload_for(user_id: &str) -> Vec<u8> {
        serde_json::to_vec(&Self {
            user_id: user_id.to_owned(),
        })
        .expect("ConnectionChangeCommand JSON serialization should be infallible")
    }
}

/// Published on [`subjects::PERM_CHANGED`] after the DB commit of any change
/// that can grant or revoke heart-rate visibility.
///
/// Deliberately coarse: it names *what* changed, never the resulting
/// permission. Receivers re-run their normal authorization query, so a
/// duplicated, reordered or forged-looking event can cause at most an extra
/// DB round-trip — never access. A lost event is covered by ws-gateway's
/// periodic re-authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PermissionChangeEvent {
    /// `users.heart_rate_visibility` changed for `user_id`.
    UserVisibilityChanged { user_id: String },
    /// `user_id`'s row in `group_members` for `group_id` changed (joined,
    /// left, or toggled `sharing`).
    GroupMembershipChanged { group_id: String, user_id: String },
    /// `group_id` no longer exists; its memberships went with it.
    GroupDeleted { group_id: String },
}

impl PermissionChangeEvent {
    pub fn payload(&self) -> Vec<u8> {
        serde_json::to_vec(self)
            .expect("PermissionChangeEvent JSON serialization should be infallible")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hr_received_subject_is_per_user() {
        assert_eq!(
            subjects::hr_received_for("6f1c2a9e-1b2c-4d5e-8f90-123456789abc").unwrap(),
            "hr.received.6f1c2a9e-1b2c-4d5e-8f90-123456789abc"
        );
    }

    #[test]
    fn hr_received_subject_rejects_tokens_that_would_escape_or_widen_it() {
        for bad in [
            "",
            "a.b",
            ".",
            "*",
            ">",
            "a*",
            "a>",
            "a b",
            "a\tb",
            "a\nb",
            "a\rb",
            "a\u{0}b",
            "a\u{3000}b",
        ] {
            assert_eq!(
                subjects::hr_received_for(bad),
                Err(subjects::InvalidSubjectToken),
                "{bad:?}"
            );
        }
        assert!(subjects::is_valid_token("user_1-A"));
    }

    #[test]
    fn permission_change_event_wire_format_is_tagged_by_kind() {
        let ev = PermissionChangeEvent::GroupMembershipChanged {
            group_id: "g1".into(),
            user_id: "u1".into(),
        };
        let json: serde_json::Value = serde_json::from_slice(&ev.payload()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "group_membership_changed", "group_id": "g1", "user_id": "u1"})
        );

        let ev = PermissionChangeEvent::UserVisibilityChanged {
            user_id: "u1".into(),
        };
        let json: serde_json::Value = serde_json::from_slice(&ev.payload()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "user_visibility_changed", "user_id": "u1"})
        );

        let ev = PermissionChangeEvent::GroupDeleted {
            group_id: "g1".into(),
        };
        let json: serde_json::Value = serde_json::from_slice(&ev.payload()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "group_deleted", "group_id": "g1"})
        );
    }

    #[test]
    fn permission_change_event_round_trips() {
        for ev in [
            PermissionChangeEvent::UserVisibilityChanged {
                user_id: "u".into(),
            },
            PermissionChangeEvent::GroupMembershipChanged {
                group_id: "g".into(),
                user_id: "u".into(),
            },
            PermissionChangeEvent::GroupDeleted {
                group_id: "g".into(),
            },
        ] {
            let back: PermissionChangeEvent = serde_json::from_slice(&ev.payload()).unwrap();
            assert_eq!(back, ev);
        }
    }

    #[test]
    fn unknown_permission_change_kind_is_rejected() {
        assert!(serde_json::from_slice::<PermissionChangeEvent>(br#"{"kind":"nope"}"#).is_err());
    }
}
