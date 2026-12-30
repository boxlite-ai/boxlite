-- Share the Dashboard catalog when present. Bootstrap the same schema for a
-- standalone pool (PostgreSQL's built-in UUID generator needs no extension).
DO $$
BEGIN
    IF to_regclass('image') IS NULL THEN
        CREATE TYPE image_version_state_enum AS ENUM ('ready','deleted');
        CREATE TYPE image_source_kind_enum AS ENUM ('pull');
        CREATE TABLE image (
            id uuid DEFAULT gen_random_uuid() CONSTRAINT image_id_pk PRIMARY KEY,
            "organizationId" uuid NOT NULL,
            name varchar(255) NOT NULL,
            "createdAt" timestamptz NOT NULL DEFAULT now(),
            "updatedAt" timestamptz NOT NULL DEFAULT now(),
            "lastUsedAt" timestamptz,
            "deletedAt" timestamptz
        );
        CREATE UNIQUE INDEX image_org_name_active_unique ON image ("organizationId", name)
            WHERE "deletedAt" IS NULL;
        CREATE INDEX image_org_lastused_index ON image ("organizationId", "lastUsedAt");
        CREATE TABLE image_version (
            id uuid DEFAULT gen_random_uuid() CONSTRAINT image_version_id_pk PRIMARY KEY,
            "imageId" uuid NOT NULL CONSTRAINT "image_version_imageId_fk" REFERENCES image ON DELETE CASCADE,
            digest varchar(71) NOT NULL,
            "sizeBytes" bigint NOT NULL,
            state image_version_state_enum NOT NULL DEFAULT 'ready',
            "sourceKind" image_source_kind_enum NOT NULL,
            "sourceSpec" jsonb NOT NULL,
            "storageRef" text NOT NULL,
            "createdAt" timestamptz NOT NULL DEFAULT now(),
            "lastUsedAt" timestamptz,
            "upstreamMissingAt" timestamptz,
            CONSTRAINT image_version_image_digest_unique UNIQUE ("imageId", digest)
        );
        CREATE INDEX image_version_image_state_index ON image_version ("imageId", state);
        CREATE TABLE image_tag (
            id uuid DEFAULT gen_random_uuid() CONSTRAINT image_tag_id_pk PRIMARY KEY,
            "imageId" uuid NOT NULL CONSTRAINT "image_tag_imageId_fk" REFERENCES image ON DELETE CASCADE,
            name varchar(128) NOT NULL,
            "versionId" uuid NOT NULL CONSTRAINT "image_tag_versionId_fk" REFERENCES image_version ON DELETE RESTRICT,
            "updatedAt" timestamptz NOT NULL DEFAULT now(),
            CONSTRAINT image_tag_image_name_unique UNIQUE ("imageId", name)
        );
        CREATE TABLE image_tag_event (
            id uuid DEFAULT gen_random_uuid() CONSTRAINT image_tag_event_id_pk PRIMARY KEY,
            "imageId" uuid NOT NULL CONSTRAINT "image_tag_event_imageId_fk" REFERENCES image ON DELETE CASCADE,
            "tagName" varchar(128) NOT NULL,
            "fromVersionId" uuid CONSTRAINT "image_tag_event_fromVersionId_fk" REFERENCES image_version ON DELETE RESTRICT,
            "toVersionId" uuid NOT NULL CONSTRAINT "image_tag_event_toVersionId_fk" REFERENCES image_version ON DELETE RESTRICT,
            "actorId" varchar,
            "createdAt" timestamptz NOT NULL DEFAULT clock_timestamp()
        );
        CREATE INDEX image_tag_event_image_created_index ON image_tag_event ("imageId", "createdAt");
    END IF;
END $$;

-- Account tables belong to the Dashboard and can be absent in local fixtures.
CREATE FUNCTION catalog_limit(org uuid, lock_org boolean) RETURNS integer
LANGUAGE plpgsql AS $$
DECLARE max_images integer;
BEGIN
    IF to_regclass('organization') IS NULL THEN
        IF lock_org THEN
            PERFORM pg_advisory_xact_lock(hashtextextended(org::text, 1));
        END IF;
        RETURN 20;
    END IF;
    IF lock_org THEN
        SELECT image_count_limit INTO max_images FROM organization WHERE id=org FOR UPDATE;
    ELSE
        SELECT image_count_limit INTO max_images FROM organization WHERE id=org;
    END IF;
    RETURN coalesce(max_images, 0);
END $$;

-- Keep the dispatch-time ownership decision across retries and operator
-- rotations. A curated image has an image_ref and no tenant image_name.
ALTER TABLE box_lifecycle
    ADD COLUMN image_ref text,
    ADD COLUMN image_name varchar(255),
    ADD COLUMN image_tag varchar(128),
    ADD COLUMN image_size_bytes bigint;

-- Before catalog support, the API sent body.image verbatim to the Runner.
-- Even "python" meant the public repository, not today's curated selector.
-- Restore ownership only: there is no evidence of an alias or a layer size.
WITH refs AS (
    SELECT box_id, convert_from(creation_response,'UTF8')::json #>> '{body,image}' AS ref
    FROM box_lifecycle WHERE state NOT IN ('DESTROYED','FAILED')
), repos AS (
    SELECT box_id, ref, regexp_replace(split_part(ref,'@',1), ':[^/]*$', '') AS repo
    FROM refs WHERE ref IS NOT NULL
), names AS (
    SELECT box_id, ref, CASE
        WHEN repo NOT LIKE '%/%' THEN 'docker.io/library/' || repo
        WHEN repo ~ '^(index\.)?docker\.io/[^/]+$' THEN 'docker.io/library/' || split_part(repo,'/',2)
        WHEN repo LIKE 'index.docker.io/%' THEN substr(repo,7)
        WHEN repo ~ '^(localhost|[^/]*[.:][^/]*)/' THEN repo
        ELSE 'docker.io/' || repo END AS normalized
    FROM repos
)
UPDATE box_lifecycle b SET image_ref=n.ref, image_name=n.normalized
FROM names n WHERE n.box_id=b.box_id AND length(n.normalized) BETWEEN 1 AND 255;

CREATE INDEX box_live_image ON box_lifecycle (org_id, image_name, box_id)
    WHERE image_name IS NOT NULL AND state NOT IN ('DESTROYED', 'FAILED');

-- Register only committed winners. An insert that lost the operation ID
-- race, a failed launch and an identical late report cannot seed an alias.
CREATE FUNCTION record_box_image() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    img uuid;
    ver uuid;
    max_images integer;
    used timestamptz := statement_timestamp();
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.image_digest IS NOT DISTINCT FROM NEW.image_digest THEN
        RETURN NULL;
    END IF;
    SELECT id INTO img FROM image
        WHERE "organizationId"=NEW.org_id AND name=NEW.image_name AND "deletedAt" IS NULL FOR NO KEY UPDATE;
    IF img IS NULL THEN
        max_images := catalog_limit(NEW.org_id, true);
        SELECT id INTO img FROM image
            WHERE "organizationId"=NEW.org_id AND name=NEW.image_name AND "deletedAt" IS NULL FOR NO KEY UPDATE;
        IF img IS NULL THEN
            -- Concurrent first pulls may have spent the last slot. Keep the
            -- running Box, as the Dashboard registrar does, without overbooking.
            IF (SELECT count(*) FROM image WHERE "organizationId"=NEW.org_id AND "deletedAt" IS NULL) >= max_images THEN
                RETURN NULL;
            END IF;
            INSERT INTO image ("organizationId", name, "lastUsedAt")
                VALUES (NEW.org_id, NEW.image_name, used) RETURNING id INTO img;
        END IF;
    END IF;
    UPDATE image SET "lastUsedAt"=used, "updatedAt"=used
        WHERE id=img AND ("lastUsedAt" IS NULL OR "lastUsedAt"<used);
    INSERT INTO image_version ("imageId", digest, "sizeBytes", "sourceKind", "sourceSpec", "storageRef", "lastUsedAt")
        VALUES (img, NEW.image_digest, NEW.image_size_bytes, 'pull',
                jsonb_build_object('sourceRef', NEW.image_ref), NEW.image_name || '@' || NEW.image_digest, used)
        ON CONFLICT ("imageId",digest) DO UPDATE
            SET "lastUsedAt"=excluded."lastUsedAt"
            WHERE image_version."lastUsedAt" IS NULL OR image_version."lastUsedAt" < excluded."lastUsedAt"
        RETURNING id INTO ver;
    IF NEW.image_tag IS NOT NULL THEN
        -- Multiple Boxes in a batch share a timestamp. Only the first
        -- updates the version, but each unbound tag still needs its ID.
        IF ver IS NULL THEN
            SELECT id INTO ver FROM image_version WHERE "imageId"=img AND digest=NEW.image_digest;
        END IF;
        INSERT INTO image_tag ("imageId", name, "versionId") VALUES (img, NEW.image_tag, ver)
            ON CONFLICT ("imageId", name) DO NOTHING;
        IF FOUND THEN
            INSERT INTO image_tag_event ("imageId","tagName","toVersionId")
                VALUES (img, NEW.image_tag, ver);
        END IF;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER record_box_image AFTER INSERT OR UPDATE OF image_digest ON box_lifecycle
    FOR EACH ROW WHEN (NEW.state='STARTED' AND NEW.image_name IS NOT NULL
        AND NEW.image_digest ~ '^sha256:[0-9a-f]{64}$' AND NEW.image_size_bytes >= 0)
    EXECUTE FUNCTION record_box_image();
