//! Opaque browser sessions, stored in Redis.
//!
//! The browser holds a 256-bit CSPRNG token (base64url, no padding) in an
//! HttpOnly cookie. Redis never sees that token: every key is addressed by
//! [`SessionId`], the hex SHA-256 of the token's bytes, so a dump of the store
//! yields nothing a browser could present.
//!
//! Redis is the only record of a session. There is no in-process cache of
//! "this token was valid a moment ago": every authenticated request asks Redis,
//! which is what makes logout and "log out everywhere" take effect at once.
//! When Redis cannot answer, callers report *unavailable* (503), never
//! *unauthenticated* (401) — an outage must not look like a mass logout, and it
//! must not let anyone in either.
//!
//! Layout (see [`crate::redis_keys`]):
//!
//! * `auth:session:v2:{id}` — hash `{user_id, created_at, expires_at}`, with a
//!   Redis TTL ending at `expires_at`. Validation checks `expires_at` itself as
//!   well, so the 30-day cap does not rest on Redis' expiry timing alone.
//! * `auth:user_sessions:v2:{user_id}` — sorted set of session ids scored by
//!   `expires_at`. Lets one user's sessions be ended without scanning the
//!   keyspace. Entries past their score are trimmed on every write, and the
//!   set's own TTL tracks its latest member, so it cannot grow without bound.
//!
//! Issuing and revoking are behind the `session-issue` feature: ws-gateway only
//! validates, and a ws-only build contains no code that can mint a session.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::redis_keys::session_key;

/// Absolute lifetime of a login. Never extended.
pub const SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// Raw token length in bytes (256 bits).
pub const TOKEN_BYTES: usize = 32;

/// Length of [`TOKEN_BYTES`] as unpadded base64url.
const TOKEN_ENCODED_LEN: usize = 43;

/// Redis Pub/Sub channel carrying [`SessionRevoked`]. Published from inside the
/// revocation scripts, so a deletion and its notification are one atomic step.
pub const REVOCATION_CHANNEL: &str = "auth:session_revoked:v2";

/// Live sessions one user may hold. A login beyond this ends the user's
/// oldest sessions (published like any revocation, so their sockets close).
/// Keeps the index, and with it logout-all's Lua loop and its Pub/Sub
/// payload, bounded however often someone logs in.
pub const MAX_SESSIONS_PER_USER: usize = 30;

/// Identifies a session: hex SHA-256 of the token. Safe to store, but still
/// kept out of logs — `Debug` is redacted.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SessionId(String);

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Wrap a stored id (from the user index or a revocation event).
    pub fn from_stored(id: String) -> Self {
        Self(id)
    }
}

impl std::fmt::Debug for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionId(..)")
    }
}

/// Parse a cookie value into the id it names.
///
/// Anything that is not exactly 32 bytes of unpadded base64url is refused
/// before Redis is consulted: old JWTs, truncated or padded values, and junk
/// all become a plain 401 at no cost.
pub fn parse_token(raw: &str) -> Option<SessionId> {
    if raw.len() != TOKEN_ENCODED_LEN
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).ok()?;
    let bytes: [u8; TOKEN_BYTES] = bytes.try_into().ok()?;
    Some(id_for_bytes(&bytes))
}

fn id_for_bytes(bytes: &[u8; TOKEN_BYTES]) -> SessionId {
    SessionId(hex::encode(Sha256::digest(bytes)))
}

/// A validated session, attached to every authenticated request (and to every
/// WebSocket for as long as it is open).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSession {
    pub user_id: String,
    pub id: SessionId,
    /// Unix seconds. The session is invalid from this instant on.
    pub expires_at: i64,
}

/// Whether a session with this `expires_at` is still usable at `now`.
///
/// The expiry instant itself is already expired, matching Redis' `EXPIREAT`.
pub fn is_live(expires_at: i64, now: i64) -> bool {
    now < expires_at
}

/// Look a session up. `Ok(None)` means "no such session" (never existed,
/// logged out, or expired); `Err` means Redis could not answer.
pub async fn lookup(
    redis: &mut redis::aio::ConnectionManager,
    id: &SessionId,
    now: i64,
) -> redis::RedisResult<Option<AuthSession>> {
    let (user_id, expires_at): (Option<String>, Option<i64>) = redis::cmd("HMGET")
        .arg(session_key(id.as_str()))
        .arg("user_id")
        .arg("expires_at")
        .query_async(redis)
        .await?;
    Ok(match (user_id, expires_at) {
        (Some(user_id), Some(expires_at)) if is_live(expires_at, now) => Some(AuthSession {
            user_id,
            id: id.clone(),
            expires_at,
        }),
        _ => None,
    })
}

/// Published on [`REVOCATION_CHANNEL`] whenever sessions are deleted.
///
/// Carries the exact ids that were removed, not a timestamp: a session created
/// after a "log out everywhere" has a different id and can never match an older
/// event, whatever the clocks say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRevoked {
    pub user_id: String,
    pub sessions: Vec<String>,
}

impl SessionRevoked {
    /// Whether this event ends `session`.
    pub fn covers(&self, session: &AuthSession) -> bool {
        self.user_id == session.user_id && self.sessions.iter().any(|s| s == session.id.as_str())
    }
}

#[cfg(feature = "session-issue")]
pub use issue::*;

#[cfg(feature = "session-issue")]
mod issue {
    use super::*;
    use crate::redis_keys::{SESSION_KEY_PREFIX, USER_SESSIONS_KEY_PREFIX, user_sessions_key};

    /// A freshly minted token and the session it opens.
    pub struct NewSession {
        /// The cookie value. Goes to the browser once and is never stored.
        pub token: String,
        pub session: AuthSession,
    }

    impl std::fmt::Debug for NewSession {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("NewSession")
                .field("session", &self.session)
                .finish_non_exhaustive()
        }
    }

    /// A new random token and its id. Exposed for tests.
    pub fn generate_token() -> (String, SessionId) {
        let mut bytes = [0u8; TOKEN_BYTES];
        rand::fill(&mut bytes);
        (URL_SAFE_NO_PAD.encode(bytes), id_for_bytes(&bytes))
    }

    /// Store the session and index it under its user, atomically.
    ///
    /// Refuses (returns 0) if the id already exists, so a token is never
    /// handed to two logins. Also trims the user's expired index entries and
    /// moves the index' own expiry to its latest member.
    ///
    /// If the user now holds more than `max` sessions, the oldest are deleted,
    /// unindexed and published as revoked, in the same step. The score is the
    /// absolute expiry, so lowest score = oldest login. The new session is
    /// never the one evicted, even when it ties with older ones created in
    /// the same second: one extra candidate is fetched and it is skipped.
    ///
    /// KEYS[1] = session key, KEYS[2] = user index
    /// ARGV    = id, user_id, created_at, expires_at, now, max,
    ///           session key prefix, channel
    pub const CREATE_SCRIPT: &str = r#"
if redis.call('EXISTS', KEYS[1]) == 1 then return 0 end
redis.call('HSET', KEYS[1], 'user_id', ARGV[2], 'created_at', ARGV[3], 'expires_at', ARGV[4])
redis.call('EXPIREAT', KEYS[1], ARGV[4])
redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', ARGV[5])
redis.call('ZADD', KEYS[2], ARGV[4], ARGV[1])
local excess = redis.call('ZCARD', KEYS[2]) - tonumber(ARGV[6])
if excess > 0 then
  local evicted = {}
  for _, old in ipairs(redis.call('ZRANGE', KEYS[2], 0, excess)) do
    if #evicted == excess then break end
    if old ~= ARGV[1] then
      redis.call('DEL', ARGV[7] .. old)
      redis.call('ZREM', KEYS[2], old)
      evicted[#evicted + 1] = old
    end
  end
  redis.call('PUBLISH', ARGV[8], cjson.encode({user_id = ARGV[2], sessions = evicted}))
end
local last = redis.call('ZRANGE', KEYS[2], -1, -1, 'WITHSCORES')
redis.call('EXPIREAT', KEYS[2], last[2])
return 1
"#;

    /// Delete one session, unindex it and announce it. Returns the owner's
    /// user id, or nil when there was nothing to delete (already gone).
    ///
    /// The index key is built here from the stored `user_id`, which is why it
    /// is not in KEYS: the caller does not know the owner beforehand. Fine on
    /// a single Redis; this would need a hash tag under Redis Cluster.
    ///
    /// KEYS[1] = session key
    /// ARGV    = id, user index prefix, channel, now
    pub const REVOKE_SCRIPT: &str = r#"
local uid = redis.call('HGET', KEYS[1], 'user_id')
if not uid then return false end
redis.call('DEL', KEYS[1])
local idx = ARGV[2] .. uid
redis.call('ZREM', idx, ARGV[1])
redis.call('ZREMRANGEBYSCORE', idx, '-inf', ARGV[4])
redis.call('PUBLISH', ARGV[3], cjson.encode({user_id = uid, sessions = {ARGV[1]}}))
return uid
"#;

    /// Delete every session of one user and announce them. Returns how many
    /// were indexed (expired-but-not-yet-trimmed entries included; deleting
    /// an already-expired key is harmless).
    ///
    /// Atomic with [`CREATE_SCRIPT`]: a login that races this either lands
    /// before it (and is revoked) or after it (and is a legitimate new login).
    ///
    /// KEYS[1] = user index
    /// ARGV    = session key prefix, user_id, channel
    pub const REVOKE_ALL_SCRIPT: &str = r#"
local ids = redis.call('ZRANGE', KEYS[1], 0, -1)
for _, id in ipairs(ids) do
  redis.call('DEL', ARGV[1] .. id)
end
redis.call('DEL', KEYS[1])
if #ids > 0 then
  redis.call('PUBLISH', ARGV[3], cjson.encode({user_id = ARGV[2], sessions = ids}))
end
return #ids
"#;

    /// Open a new session for `user_id`.
    ///
    /// Always a fresh token: nothing the browser presents is ever adopted,
    /// which is what rules out session fixation.
    pub async fn create(
        redis: &mut redis::aio::ConnectionManager,
        user_id: &str,
        now: i64,
    ) -> redis::RedisResult<NewSession> {
        let expires_at = now + SESSION_TTL_SECS;
        // A collision of 256-bit random values does not happen; the retry only
        // keeps the "never reuse an id" rule from resting on that.
        for _ in 0..2 {
            let (token, id) = generate_token();
            let created: i64 = redis::Script::new(CREATE_SCRIPT)
                .key(session_key(id.as_str()))
                .key(user_sessions_key(user_id))
                .arg(id.as_str())
                .arg(user_id)
                .arg(now)
                .arg(expires_at)
                .arg(now)
                .arg(MAX_SESSIONS_PER_USER)
                .arg(SESSION_KEY_PREFIX)
                .arg(REVOCATION_CHANNEL)
                .invoke_async(redis)
                .await?;
            if created == 1 {
                return Ok(NewSession {
                    token,
                    session: AuthSession {
                        user_id: user_id.to_string(),
                        id,
                        expires_at,
                    },
                });
            }
        }
        Err(redis::RedisError::from((
            redis::ErrorKind::Client,
            "session id collision",
        )))
    }

    /// End one session. Idempotent: `Ok(None)` when it was already gone.
    pub async fn revoke(
        redis: &mut redis::aio::ConnectionManager,
        id: &SessionId,
        now: i64,
    ) -> redis::RedisResult<Option<String>> {
        redis::Script::new(REVOKE_SCRIPT)
            .key(session_key(id.as_str()))
            .arg(id.as_str())
            .arg(USER_SESSIONS_KEY_PREFIX)
            .arg(REVOCATION_CHANNEL)
            .arg(now)
            .invoke_async(redis)
            .await
    }

    /// End every session of `user_id`, including the caller's own.
    pub async fn revoke_all(
        redis: &mut redis::aio::ConnectionManager,
        user_id: &str,
    ) -> redis::RedisResult<u64> {
        redis::Script::new(REVOKE_ALL_SCRIPT)
            .key(user_sessions_key(user_id))
            .arg(SESSION_KEY_PREFIX)
            .arg(user_id)
            .arg(REVOCATION_CHANNEL)
            .invoke_async(redis)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_for(bytes: [u8; TOKEN_BYTES]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    #[test]
    fn accepts_exactly_32_bytes_of_unpadded_base64url() {
        let t = token_for([7u8; TOKEN_BYTES]);
        assert_eq!(t.len(), TOKEN_ENCODED_LEN);
        let id = parse_token(&t).expect("valid token");
        assert_eq!(id.as_str().len(), 64);
        assert!(id.as_str().bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn the_id_is_a_hash_not_the_token() {
        let t = token_for([7u8; TOKEN_BYTES]);
        let id = parse_token(&t).unwrap();
        assert_ne!(id.as_str(), t);
        assert!(!id.as_str().contains(&t));
        // Deterministic: the same token always names the same session.
        assert_eq!(parse_token(&t), Some(id));
    }

    #[test]
    fn different_tokens_name_different_sessions() {
        assert_ne!(
            parse_token(&token_for([1u8; TOKEN_BYTES])),
            parse_token(&token_for([2u8; TOKEN_BYTES]))
        );
    }

    #[test]
    fn rejects_malformed_tokens() {
        let good = token_for([9u8; TOKEN_BYTES]);
        let cases = [
            String::new(),
            good[..42].to_string(), // truncated
            format!("{good}A"),     // too long
            format!("{good}="),     // padded
            good.replace(|c: char| c.is_ascii_alphanumeric(), "+"), // wrong alphabet
            URL_SAFE_NO_PAD.encode([0u8; 16]), // too short a secret
            "eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJ4In0.sig".to_string(), // old JWT
            format!("{}.{}", &good[..20], &good[21..]), // old refresh shape
            " ".repeat(TOKEN_ENCODED_LEN),
        ];
        for c in cases {
            assert!(parse_token(&c).is_none(), "{c:?} must be rejected");
        }
    }

    #[test]
    fn rejects_43_characters_that_do_not_decode_to_32_bytes() {
        // 43 base64url characters carry 258 bits; the last character's low
        // bits must be zero for a canonical 32-byte encoding.
        let mut t = token_for([0u8; TOKEN_BYTES]);
        t.pop();
        t.push('B');
        assert!(parse_token(&t).is_none());
    }

    #[test]
    fn session_id_debug_is_redacted() {
        let id = parse_token(&token_for([3u8; TOKEN_BYTES])).unwrap();
        assert_eq!(format!("{id:?}"), "SessionId(..)");
    }

    #[test]
    fn expiry_boundary() {
        assert!(is_live(100, 99));
        assert!(!is_live(100, 100));
        assert!(!is_live(100, 101));
    }

    fn session(user: &str, id: &str) -> AuthSession {
        AuthSession {
            user_id: user.into(),
            id: SessionId::from_stored(id.into()),
            expires_at: 0,
        }
    }

    #[test]
    fn revocation_covers_only_the_named_sessions_of_the_named_user() {
        let ev = SessionRevoked {
            user_id: "u1".into(),
            sessions: vec!["a".into(), "b".into()],
        };
        assert!(ev.covers(&session("u1", "a")));
        assert!(ev.covers(&session("u1", "b")));
        // A session created after the event has a new id.
        assert!(!ev.covers(&session("u1", "c")));
        // Never another user's, even with a matching id.
        assert!(!ev.covers(&session("u2", "a")));
    }

    #[test]
    fn revocation_event_matches_the_lua_encoding() {
        // cjson.encode({user_id = uid, sessions = {id}}) — key order varies.
        let ev: SessionRevoked =
            serde_json::from_str(r#"{"sessions":["x"],"user_id":"u"}"#).unwrap();
        assert_eq!(
            ev,
            SessionRevoked {
                user_id: "u".into(),
                sessions: vec!["x".into()]
            }
        );
    }

    #[cfg(feature = "session-issue")]
    #[test]
    fn generated_tokens_parse_back_to_their_id() {
        let (t, id) = generate_token();
        assert_eq!(parse_token(&t), Some(id));
        let (t2, id2) = generate_token();
        assert_ne!(t, t2);
        assert_ne!(parse_token(&t), Some(id2));
    }
}
