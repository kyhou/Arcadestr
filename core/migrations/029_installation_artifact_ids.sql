-- ADP 0.4.0: a listing carries one artifact per target. Installations and
-- retained packages pin the artifact-id they were resolved from, alongside the
-- digest, format, and target already recorded.
ALTER TABLE installations ADD COLUMN artifact_id TEXT NOT NULL DEFAULT '';
ALTER TABLE retained_packages ADD COLUMN artifact_id TEXT NOT NULL DEFAULT '';
