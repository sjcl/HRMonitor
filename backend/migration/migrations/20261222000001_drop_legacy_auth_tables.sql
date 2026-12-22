-- Drop what is left of the Auth.js adapter schema.
--
-- `sessions` held Auth.js database sessions. Login sessions have lived in
-- Redis (auth:session:v2:*) since the move to opaque sessions, and nothing
-- reads or writes this table.
DROP TABLE IF EXISTS sessions;

-- Auth.js `linkAccount` stored the provider's OAuth tokens here. Nothing ever
-- read them, and the Rust login flow never writes them, so rows created before
-- the auth migration may still hold old Discord tokens in plain text.
ALTER TABLE accounts
  DROP COLUMN IF EXISTS access_token,
  DROP COLUMN IF EXISTS refresh_token,
  DROP COLUMN IF EXISTS expires_at,
  DROP COLUMN IF EXISTS token_type,
  DROP COLUMN IF EXISTS scope,
  DROP COLUMN IF EXISTS id_token;
