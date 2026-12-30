-- NULL identifies creations whose original decision was not recorded.
-- Current lifecycle state cannot reconstruct that decision reliably.
ALTER TABLE box_lifecycle ADD COLUMN creation_superseded boolean;
