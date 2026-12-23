-- Faces are aligned before they are embedded (adr/0073). An embedding made
-- without that is not comparable with one made with it, and nothing it was
-- made from was kept, so every enrollment is dropped. Identities stay, to be
-- enrolled again from photos, and so does the match history.
DELETE FROM face_enrollments;
