-- Preserve the name alongside the immutable Create response. Names need
-- not be unique; callers must use an ID if two live boxes share a name.
ALTER TABLE box_lifecycle ADD COLUMN name text;
UPDATE box_lifecycle
SET name = convert_from(creation_response, 'UTF8')::json #>> '{body,name}';
CREATE INDEX box_name ON box_lifecycle (org_id, region_id, name)
    WHERE NOT delete_requested AND state <> 'DESTROYED';
