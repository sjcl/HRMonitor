-- Bearer tokens for self-hosted heart-rate clients (POST /api/ingest/heart-rates).
--
-- The raw token (`hrm_` + base64url of 32 CSPRNG bytes) is shown to the user
-- once at creation and never stored: only its SHA-256 hex digest is kept.
-- `token_prefix` is the first few characters, safe to display, so a user can
-- tell their tokens apart.
--
-- Revocation is a soft delete (`revoked_at`) so the management UI and logs can
-- still attribute past use; every authentication query filters on
-- `revoked_at IS NULL`.
CREATE TABLE ingest_tokens (
    id           TEXT PRIMARY KEY DEFAULT gen_random_uuid()::TEXT,
    user_id      TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 50),
    token_prefix TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    last_used_at TIMESTAMPTZ,
    expires_at   TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Per-user listing and the active-token cap both only look at live tokens.
CREATE INDEX idx_ingest_tokens_user_active
    ON ingest_tokens (user_id, created_at)
    WHERE revoked_at IS NULL;
