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

CREATE FUNCTION catalog_limit(org uuid, lock_org boolean) RETURNS integer
LANGUAGE plpgsql AS $$
DECLARE max_images integer;
BEGIN
    -- POC only: pools without the Dashboard organization table have no row
    -- to protect the 20-image quota. Revisit this fallback before production.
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

-- Only the successful inserts in a statement contribute to a batch.
CREATE TYPE catalog_boot AS (
    org uuid, name text, ref text, tag text, digest text, bytes bigint, op text
);

CREATE FUNCTION record_box_images(boots catalog_boot[]) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    boot catalog_boot;
    current_org uuid;
    current_name text;
    current_digest text;
    img uuid;
    ver uuid;
    max_images integer;
    used timestamptz := statement_timestamp();
    cutoff timestamptz := used - interval '30 seconds';
    last_used timestamptz;
BEGIN
    -- Take the organization row before any of its images, and only if
    -- some resolved name needs a slot. Never go back for it after an image.
    FOR boot IN
        -- Preserve the first operation's alias even when another digest
        -- sorts before it. Every distinct version still gets recorded.
        SELECT DISTINCT ON (org,name,digest,binding)
            org,name,ref,binding,digest,bytes,op
        FROM (SELECT b.*, CASE WHEN row_number() OVER
                  (PARTITION BY org,name,tag ORDER BY digest IS NULL,op)=1 THEN tag END AS binding
              FROM unnest(boots) b) versions
        ORDER BY org,name,digest,binding,op
    LOOP
        IF current_org IS DISTINCT FROM boot.org THEN
            current_org := boot.org;
            current_name := NULL;
            max_images := NULL;
            IF cardinality(boots) > 1 AND EXISTS (SELECT FROM unnest(boots) b
                WHERE b.org=current_org AND b.digest IS NOT NULL
                AND NOT EXISTS (SELECT FROM image i WHERE i."organizationId"=b.org
                    AND i.name=b.name AND i."deletedAt" IS NULL)) THEN
                max_images := catalog_limit(current_org, true);
            END IF;
        END IF;
        IF current_name IS DISTINCT FROM boot.name THEN
            current_name := boot.name;
            current_digest := NULL;
            -- Also protect a live reference with no digest against Dashboard
            -- deletion. NULL digests sort last and never seed a version.
            SELECT id,"lastUsedAt" INTO img,last_used FROM image WHERE "organizationId"=current_org
                AND name=current_name AND "deletedAt" IS NULL FOR NO KEY UPDATE;
            IF boot.digest IS NULL THEN
                CONTINUE;
            END IF;
            IF img IS NULL THEN
                IF cardinality(boots) = 1 THEN
                    -- No prior image row is held on a single-name miss.
                    max_images := catalog_limit(current_org, true);
                    SELECT id,"lastUsedAt" INTO img,last_used FROM image WHERE "organizationId"=current_org
                        AND name=current_name AND "deletedAt" IS NULL FOR NO KEY UPDATE;
                ELSIF max_images IS NULL THEN
                    -- A concurrent delete won after the quota precheck.
                    -- Restart the mixed batch from fresh snapshots.
                    RAISE EXCEPTION 'catalog changed during registration' USING ERRCODE='40001';
                END IF;
            END IF;
            IF img IS NULL THEN
                IF (SELECT count(*) FROM image WHERE "organizationId"=current_org
                    AND "deletedAt" IS NULL) < max_images THEN
                    INSERT INTO image ("organizationId", name, "lastUsedAt")
                        VALUES (current_org, current_name, used) RETURNING id INTO img;
                END IF;
            ELSIF last_used IS NULL OR last_used <= cutoff THEN
                UPDATE image SET "lastUsedAt"=used, "updatedAt"=used WHERE id=img;
            ELSE
                -- In place of the image update, check the first digest. On a
                -- hot hit skip the upsert, which locks even a filtered conflict.
                SELECT id INTO ver FROM image_version WHERE "imageId"=img
                    AND digest=boot.digest AND "lastUsedAt" > cutoff;
                IF FOUND THEN
                    current_digest := boot.digest;
                END IF;
            END IF;
        END IF;
        CONTINUE WHEN img IS NULL OR boot.digest IS NULL;
        IF current_digest IS DISTINCT FROM boot.digest THEN
            current_digest := boot.digest;
            INSERT INTO image_version ("imageId",digest,"sizeBytes","sourceKind","sourceSpec","storageRef","lastUsedAt")
                VALUES (img, boot.digest, boot.bytes, 'pull', jsonb_build_object('sourceRef',boot.ref),
                        current_name || '@' || boot.digest, used)
                ON CONFLICT ("imageId",digest) DO UPDATE SET "lastUsedAt"=excluded."lastUsedAt"
                WHERE image_version."lastUsedAt" IS NULL OR image_version."lastUsedAt" <= cutoff
                RETURNING id INTO ver;
        END IF;
        CONTINUE WHEN boot.tag IS NULL;
        IF ver IS NULL THEN
            SELECT id INTO ver FROM image_version WHERE "imageId"=img AND digest=boot.digest;
        END IF;
        INSERT INTO image_tag ("imageId", name, "versionId") VALUES (img, boot.tag, ver)
            ON CONFLICT ("imageId", name) DO NOTHING;
        IF FOUND THEN
            INSERT INTO image_tag_event ("imageId","tagName","toVersionId")
                VALUES (img, boot.tag, ver);
        END IF;
    END LOOP;
END $$;

CREATE FUNCTION record_created_images() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE boots catalog_boot[];
BEGIN
    SELECT array_agg((org_id,image_name,image_ref,image_tag,
        CASE WHEN image_digest ~ '^sha256:[0-9a-f]{64}$' AND image_size_bytes >= 0
             THEN image_digest END, image_size_bytes,operation_id)::catalog_boot)
        INTO boots FROM created WHERE state='STARTED' AND image_name IS NOT NULL;
    IF boots IS NOT NULL THEN
        PERFORM record_box_images(boots);
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER record_created_images AFTER INSERT ON box_lifecycle
    REFERENCING NEW TABLE AS created FOR EACH STATEMENT EXECUTE FUNCTION record_created_images();

CREATE FUNCTION record_late_image() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM record_box_images(ARRAY[(NEW.org_id,NEW.image_name,NEW.image_ref,NEW.image_tag,
        NEW.image_digest,NEW.image_size_bytes,NEW.operation_id)::catalog_boot]);
    RETURN NULL;
END $$;
CREATE TRIGGER record_late_image AFTER UPDATE OF image_digest ON box_lifecycle
    FOR EACH ROW WHEN (OLD.image_digest IS NULL AND NEW.state='STARTED' AND NEW.image_name IS NOT NULL
        AND NEW.image_digest ~ '^sha256:[0-9a-f]{64}$' AND NEW.image_size_bytes >= 0)
    EXECUTE FUNCTION record_late_image();
