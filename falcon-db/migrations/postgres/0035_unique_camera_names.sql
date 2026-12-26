-- PostgreSQL twin of sqlite/0035_unique_camera_names.sql (adr/0089).
--
-- Servers of the old version may still run and add cameras: none may slip in
-- between the renames and the index.
LOCK TABLE cameras IN SHARE ROW EXCLUSIVE MODE;

CREATE TABLE camera_renames AS
WITH RECURSIVE
shared AS (
    SELECT name FROM cameras GROUP BY name HAVING COUNT(*) > 1
),
numbers(n) AS (
    SELECT CAST(2 AS BIGINT)
    UNION ALL
    SELECT n + 1 FROM numbers WHERE n < (SELECT COUNT(*) FROM cameras) + 2
),
free AS (
    SELECT s.name, s.name || ' ' || CAST(n.n AS TEXT) AS new_name,
           ROW_NUMBER() OVER (PARTITION BY s.name ORDER BY n.n) AS place
    FROM shared s CROSS JOIN numbers n
    WHERE s.name || ' ' || CAST(n.n AS TEXT) NOT IN (SELECT name FROM cameras)
),
ranked AS (
    SELECT id, name,
           ROW_NUMBER() OVER (PARTITION BY name ORDER BY created_at, id COLLATE "C") - 1 AS place
    FROM cameras
)
SELECT r.id AS camera_id, r.name AS old_name, f.new_name
FROM ranked r JOIN free f ON f.name = r.name AND f.place = r.place;

INSERT INTO audit_log (id, occurred_at, actor, action, resource, resource_id, details_json)
SELECT camera_id,
       to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US') || '000Z',
       'system', 'camera.rename', 'camera', camera_id,
       json_build_object('from', old_name, 'to', new_name)::text
FROM camera_renames;

UPDATE cameras
SET name = r.new_name,
    updated_at = to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US') || '000Z',
    config_revision = config_revision + 1
FROM camera_renames r
WHERE cameras.id = r.camera_id;

DROP TABLE camera_renames;

-- Over a digest, as a B-tree entry holds about 2,700 bytes at most and a name
-- may be longer. `decode` turns the text into the bytes `sha256` takes, once
-- its backslashes are escaped; unlike `convert_to` it is allowed in an index.
CREATE UNIQUE INDEX idx_cameras_name
    ON cameras (sha256(decode(replace(name, E'\\', E'\\\\'), 'escape')));
