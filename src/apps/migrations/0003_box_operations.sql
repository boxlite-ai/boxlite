-- A target version has exactly one author. The response and typed terminal
-- proof survive result confirmation and subsequent changes to this box.
ALTER TABLE box_lifecycle_intent
    -- Cancellation keeps the operation ID but relinquishes the version.
    -- NULL cannot supersede a Box or conflict with a new intent's version.
    ALTER COLUMN target_version DROP NOT NULL,
    DROP CONSTRAINT box_lifecycle_intent_desired_state_check,
    ADD CONSTRAINT box_lifecycle_intent_desired_state_check
        CHECK (desired_state IN ('STARTED', 'STOPPED', 'DESTROYED')),
    -- Preserve the order seen at admission after the Box reaches version 2.
    ADD COLUMN precedes_creation boolean NOT NULL DEFAULT false,
    ADD COLUMN request_hash text,
    ADD COLUMN terminal bytea,
    ADD COLUMN response bytea;

CREATE UNIQUE INDEX lifecycle_operation_once ON box_lifecycle_intent (org_id, operation_id);
ALTER TABLE box_lifecycle ADD COLUMN image_digest text;
