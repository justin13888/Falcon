-- Sign-ins at the OIDC issuer that were started and not finished (adr/0103).
-- Whichever server the browser comes back to finishes one, once. `state_hash`
-- is the SHA-256 of what the browser holds; the row alone signs nobody in.
CREATE TABLE oidc_logins (
    state_hash    TEXT PRIMARY KEY,
    nonce         TEXT NOT NULL,
    code_verifier TEXT NOT NULL,
    return_to     TEXT NOT NULL,
    expires_at    TEXT NOT NULL
);
CREATE INDEX idx_oidc_logins_expires ON oidc_logins(expires_at);
