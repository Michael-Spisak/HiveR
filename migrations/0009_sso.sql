-- SSO replaces Cloudflare Access: apps are matched by their SSO client id, nodes by their token alone,
-- admins by the SSO role.
ALTER TABLE apps RENAME COLUMN access_client_id TO sso_client_id;
ALTER TABLE nodes DROP COLUMN access_client_id;
DROP TABLE app_keys;
DROP TABLE admin_users;

CREATE TABLE admin_sessions (
  token_hash bytea PRIMARY KEY,            -- SHA-256 of the cookie value
  sub        text NOT NULL,
  sid        text NOT NULL,                -- SSO session, for back-channel logout
  email      text NOT NULL,
  csrf       text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL
);
