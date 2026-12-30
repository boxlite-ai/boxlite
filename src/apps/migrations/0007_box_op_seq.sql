-- Preserve existing sequence numbers, pending claims and uniqueness constraints.
ALTER TABLE box_lifecycle RENAME COLUMN box_version TO box_op_seq;
ALTER TABLE box_lifecycle_intent RENAME COLUMN target_version TO target_box_op_seq;
