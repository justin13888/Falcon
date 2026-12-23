-- PostgreSQL twin of sqlite/0024_llhls_default.sql (adr/0068).
UPDATE cameras SET settings_json = jsonb_set(settings_json::jsonb, '{llhls}', 'true')::text
WHERE settings_json IS NOT NULL;
