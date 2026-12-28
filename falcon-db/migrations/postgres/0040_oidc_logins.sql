-- PostgreSQL twin of sqlite/0040_oidc_logins.sql (adr/0103). Storage forms:
-- 0001_init.sql.
CREATE TABLE oidc_logins (
    state_hash    TEXT PRIMARY KEY,
    nonce         TEXT NOT NULL,
    code_verifier TEXT NOT NULL,
    return_to     TEXT NOT NULL,
    expires_at    TEXT COLLATE "C" NOT NULL
);
CREATE INDEX idx_oidc_logins_expires ON oidc_logins(expires_at);
