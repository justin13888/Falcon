-- Local identity (adr/0005, adr/0039): accounts, their per-camera grants,
-- server-side sessions and scoped API tokens.
--
-- `username` is stored lowercased, so the UNIQUE constraint is the
-- case-insensitive one a login compares under. `password_hash` is an
-- argon2id PHC string, NULL for an account that only signs in through
-- OIDC. An OIDC account is keyed by (`oidc_issuer`, `oidc_subject`).
--
-- Sessions and API tokens store only the SHA-256 of their secret: the
-- secret is 256 random bits, so a fast hash is as strong as a slow one, and
-- a leaked table holds nothing a client can present.
CREATE TABLE users (
    id             TEXT PRIMARY KEY,
    username       TEXT NOT NULL UNIQUE,
    display_name   TEXT,
    password_hash  TEXT,
    role           TEXT NOT NULL,                -- viewer|operator|admin
    all_cameras    BOOLEAN NOT NULL DEFAULT 0,
    disabled       BOOLEAN NOT NULL DEFAULT 0,
    oidc_issuer    TEXT,
    oidc_subject   TEXT,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    UNIQUE (oidc_issuer, oidc_subject)
);

CREATE TABLE camera_grants (
    user_id    TEXT NOT NULL,
    camera_id  TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (user_id, camera_id),
    FOREIGN KEY (user_id)   REFERENCES users(id)   ON DELETE CASCADE,
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);
CREATE INDEX idx_camera_grants_camera ON camera_grants(camera_id);

CREATE TABLE sessions (
    id         TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    user_id    TEXT NOT NULL,
    transport  TEXT NOT NULL,                    -- cookie|bearer
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_sessions_user    ON sessions(user_id);
CREATE INDEX idx_sessions_expires ON sessions(expires_at);

CREATE TABLE api_tokens (
    id           TEXT PRIMARY KEY,
    token_hash   TEXT NOT NULL UNIQUE,
    user_id      TEXT NOT NULL,
    name         TEXT NOT NULL,
    scopes       TEXT NOT NULL,                  -- space-separated scope names
    created_at   TEXT NOT NULL,
    expires_at   TEXT,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_api_tokens_user ON api_tokens(user_id);
