-- Runtime configuration in the database (adr/0046): a camera is its row,
-- and the global runtime settings are one document.
--
-- `settings_json` is the camera's settings document (falcon_core
-- `CameraSettings`); NULL is the defaults. `credentials_sealed` is the
-- username and password sealed under the master key (falcon-storage
-- `CredentialSealer`); NULL is anonymous. `config_revision` is bumped by
-- every write to the camera's configuration, never by a state change, so
-- the reconciler can tell which chains to rebuild.
ALTER TABLE cameras ADD COLUMN settings_json TEXT;
ALTER TABLE cameras ADD COLUMN credentials_sealed BLOB;
ALTER TABLE cameras ADD COLUMN config_revision INTEGER NOT NULL DEFAULT 1;

-- One row, written the first time the settings are saved; until then the
-- defaults apply at revision 0. `document` is falcon_core
-- `RuntimeSettings` as JSON.
CREATE TABLE runtime_settings (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    document   TEXT NOT NULL,
    revision   INTEGER NOT NULL,
    updated_at TEXT NOT NULL
);
