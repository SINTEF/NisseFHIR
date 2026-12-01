-- Small key/value table for server-wide state shared by every replica.
--
-- Keys in use:
-- * `cursor_secret`: generated HMAC key for operation paging cursors, used when
--   `CURSOR_SECRET` is not configured, so that all replicas accept
--   each other's cursors without extra configuration.
CREATE TABLE server_state (
    key        TEXT        PRIMARY KEY,
    value      TEXT        NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
