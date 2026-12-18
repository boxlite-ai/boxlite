-- Copyright 2026 BoxLite AI
-- SPDX-License-Identifier: AGPL-3.0
-- Run once on an offline preview primary, never as an API startup migration.
-- Keep all writers stopped through the reader switch. See apps/api/README.md.
DO $convert$
DECLARE
  item record;
  managed jsonb;
  launch jsonb;
  boot jsonb;
  expected jsonb;
  saved outbound_proxy_reference%ROWTYPE;
BEGIN
  IF pg_is_in_recovery() OR current_setting('transaction_read_only') <> 'off' THEN
    RAISE EXCEPTION 'Preview conversion requires a writable primary';
  END IF;

  -- NOWAIT also detects an idle transaction that has already written a row.
  LOCK TABLE box, runner, box_migration, outbound_proxy_registration,
    outbound_proxy_revision, outbound_proxy_reference IN ACCESS EXCLUSIVE MODE NOWAIT;

  IF NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='box'::regclass
                 AND attname='outboundControl' AND NOT attisdropped) THEN
    IF EXISTS (SELECT 1 FROM outbound_proxy_reference WHERE intent IS NULL) THEN
      RAISE EXCEPTION 'Missing preview ownership records';
    END IF;
    RETURN;
  END IF;

  FOR item IN
    SELECT b.id, b."organizationId" AS org, b."runnerId"::text AS assigned, b.state::text AS state,
           b."desiredState"::text AS desired, b.pending, b."prevRunnerId" AS previous,
           b."outboundControl" AS control, b."outboundControlDueAt" AS due,
           r."apiVersion" AS version, p AS pin, reg.current_revision, reg.rollout_pending,
           m.state::text AS migration
      FROM box b
      LEFT JOIN runner r ON r.id=b."runnerId"
      LEFT JOIN box_migration m ON m."boxId"=b.id
      LEFT JOIN outbound_proxy_reference p ON p.box_id=b.id AND p.organization_id=b."organizationId"
      LEFT JOIN outbound_proxy_registration reg ON reg.id=p.registration_id AND reg.organization_id=p.organization_id
     WHERE b."outboundControl" IS NOT NULL OR p.box_id IS NOT NULL OR b."outboundControlDueAt" IS NOT NULL
     ORDER BY b.id
  LOOP
    managed := item.control->'managed';
    IF item.control ?| ARRAY['pending','bootstrap','bootstrapRetirement']
       OR managed ?| ARRAY['pending','restoration','claim','unbindRelease'] THEN
      RAISE EXCEPTION 'Unsettled preview operation for Box %', item.id;
    END IF;
    -- A direct policy without a protected owner needs no reference.
    IF managed IS NULL AND (item.pin).box_id IS NULL AND item.due IS NULL
       AND NOT (item.control ? 'bootstrapGeneration') THEN
      CONTINUE;
    END IF;

    launch := managed->'launch';
    boot := launch->'key';
    IF NOT coalesce(
      item.control->'version' = '1'::jsonb AND item.version='2'
      AND item.previous IS NULL AND NOT item.pending AND item.state=item.desired
      AND (item.migration IS NULL OR item.migration='completed')
      AND (item.pin).kind='committed' AND (item.pin).udp='blocked'
      AND (item.pin).attempt_id ~ '^[A-Za-z0-9_-]{1,128}$'
      AND (item.pin).runtime_epoch ~ '^[A-Za-z0-9_-]{1,128}$'
      AND ((item.pin).purpose <> 'bootstrap' OR (
        (item.pin).attempt_id=boot->>'attempt_id' AND (item.pin).registration_id::text=boot->>'registration_id'
        AND (item.pin).revision::text=boot->>'registration_revision'))
      AND (item.pin).runner_id=item.assigned AND managed->>'runnerId'=item.assigned
      AND managed->>'epoch'=(item.pin).runtime_epoch
      AND managed->'binding'=jsonb_build_object('epoch',(item.pin).runtime_epoch,
        'registration_id',(item.pin).registration_id::text,'registration_revision',(item.pin).revision::text)
      AND boot->>'runner_id'=item.assigned AND boot->>'attempt_id'=item.control->>'bootstrapGeneration'
      AND boot->>'attempt_id' ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
      AND boot->>'attempt_id'<>'00000000-0000-0000-0000-000000000000'
      AND boot ?& ARRAY['registration_id','registration_revision']
      AND ((boot->'registration_id'='null' AND boot->'registration_revision'='null') OR
           (boot->>'registration_id' ~ '^[0-9a-f-]{36}$' AND boot->>'registration_revision' ~ '^[1-9][0-9]*$'))
      AND launch->>'generation' ~ '^[A-Za-z0-9_-]{1,128}$'
      AND launch->>'nativeId' ~ '^[A-Za-z0-9_-]{1,128}$'
      AND boot#>>'{policy,policy,mode}' IN ('enabled','disabled')
      AND jsonb_typeof(boot#>'{policy,policy,allow_net}')='array'
      AND boot#>>'{policy,revision}' ~ '^[A-Za-z0-9_-]{1,128}$'
      AND ((boot->'policy') - ARRAY['policy','revision'])='{}'
      AND ((boot#>'{policy,policy}') - ARRAY['mode','allow_net'])='{}'
      AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(boot#>'{policy,policy,allow_net}') AS rule
                      WHERE jsonb_typeof(rule)<>'string')
      AND (boot - ARRAY['runner_id','attempt_id','registration_id','registration_revision','policy'])='{}'
      AND ((item.state='started' AND NOT (managed ? 'retirement')) OR
           (item.state='stopped' AND managed->'retirement' @> '{"terminated":true,"resolved":true}'))
      AND (item.due IS NULL OR (item.rollout_pending AND (item.pin).revision < item.current_revision
           AND managed->>'rolloutRetry' = (item.pin).registration_id::text || ':' || item.current_revision::text)),
      false) THEN
      RAISE EXCEPTION 'Unverified preview ownership for Box %', item.id;
    END IF;

    -- The original boot key can differ from the current pin after a switch.
    -- Preserve both identities, including the last committed update attempt.
    expected := jsonb_build_object('key',boot,'nativeId',launch->'nativeId','generation',launch->'generation',
       'epoch',managed->'epoch','phase',CASE WHEN item.state='started' THEN 'running' ELSE 'stopped' END);
    IF item.due IS NOT NULL THEN
      expected := expected || jsonb_build_object('rotation', jsonb_build_object(
        'revision',item.current_revision,'after',extract(epoch FROM item.due)));
    END IF;
    UPDATE outbound_proxy_reference SET intent=expected
     WHERE box_id=item.id AND kind='committed' AND intent IS NULL;
    SELECT * INTO STRICT saved FROM outbound_proxy_reference WHERE box_id=item.id AND kind='committed';
    IF to_jsonb(saved) IS DISTINCT FROM jsonb_set(to_jsonb(item.pin),'{intent}',expected) THEN
      RAISE EXCEPTION 'Conflicting proxy reference for Box %',item.id;
    END IF;
  END LOOP;
  IF EXISTS (SELECT 1 FROM pg_locks WHERE relation IN ('box'::regclass, 'runner'::regclass,
        'box_migration'::regclass,'outbound_proxy_reference'::regclass,
        'outbound_proxy_registration'::regclass,'outbound_proxy_revision'::regclass) AND NOT granted) THEN
    RAISE EXCEPTION 'Another session requested preview access during conversion';
  END IF;
END
$convert$;
