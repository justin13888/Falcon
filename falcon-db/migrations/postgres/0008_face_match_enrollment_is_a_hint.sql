-- PostgreSQL twin of sqlite/0008_face_match_enrollment_is_a_hint.sql:
-- deleting one enrollment must not delete the match history it produced,
-- so `face_matches.enrollment_id` loses its cascading foreign key and
-- becomes a hint. Deleting an identity still cascades to its matches.
--
-- PostgreSQL drops a constraint in place, so there is no table rebuild.
ALTER TABLE face_matches DROP CONSTRAINT face_matches_enrollment_id_fkey;
