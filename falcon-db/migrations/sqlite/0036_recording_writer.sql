-- The server writing a recording (adr/0092), as `chunks.writer` names a
-- chunk's. NULL for a server that is alone, or from before this migration.
ALTER TABLE recordings ADD COLUMN writer TEXT;
