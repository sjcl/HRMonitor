-- Drop the email columns left over from the Auth.js era.
--
-- The Discord login flow requests the `identify` scope only, so no email is
-- ever received, and no code reads or writes these columns.
ALTER TABLE users DROP COLUMN IF EXISTS primary_email;

ALTER TABLE accounts
  DROP COLUMN IF EXISTS provider_email,
  DROP COLUMN IF EXISTS provider_email_verified;
