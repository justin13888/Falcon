-- A camera's name belongs to one camera (adr/0089).
--
-- Of the cameras that share a name the oldest keeps it. Each other one gets
-- the name, a space and a number: the lowest from 2 that gives a name no
-- camera has. Two names cannot be numbered into one: what follows the last
-- space tells the number, and what precedes it the name.
CREATE TABLE camera_renames AS
WITH RECURSIVE
shared AS (
    SELECT name FROM cameras GROUP BY name HAVING COUNT(*) > 1
),
-- One number more than there are cameras, so enough stay free.
numbers(n) AS (
    SELECT 2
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
           ROW_NUMBER() OVER (PARTITION BY name ORDER BY created_at, id) - 1 AS place
    FROM cameras
)
SELECT r.id AS camera_id, r.name AS old_name, f.new_name
FROM ranked r JOIN free f ON f.name = r.name AND f.place = r.place;

-- The audit log says who was renamed, and `Pool::migrate` logs it from there.
-- An entry needs a UUID: the camera's own serves, as no entry has it.
INSERT INTO audit_log (id, occurred_at, actor, action, resource, resource_id, details_json)
SELECT camera_id, strftime('%Y-%m-%dT%H:%M:%f', 'now') || '000000Z', 'system', 'camera.rename',
       'camera', camera_id, json_object('from', old_name, 'to', new_name)
FROM camera_renames;

UPDATE cameras
SET name = (SELECT new_name FROM camera_renames WHERE camera_id = cameras.id),
    updated_at = strftime('%Y-%m-%dT%H:%M:%f', 'now') || '000000Z',
    config_revision = config_revision + 1
WHERE id IN (SELECT camera_id FROM camera_renames);

DROP TABLE camera_renames;

CREATE UNIQUE INDEX idx_cameras_name ON cameras(name);
