// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'

// An error clears pending even if the original create can still finish.
// Registration, migration replay and secret authorization use the same Box alias.
export const MIGRATION_ELIGIBLE = `
  NOT b.pending AND b."organizationId" <> '${BOX_WARM_POOL_UNASSIGNED_ORGANIZATION}'
  AND ((b.state = 'stopped' AND b."desiredState" = 'stopped') OR (
    b.state = 'error' AND b."creationAdmission" = 'admitted'
    AND b."desiredState" IN ('started', 'stopped')
    AND NOT EXISTS (
      SELECT 1 FROM job work WHERE work."resourceType" = 'BOX'
        AND work."resourceId" = b.id AND work."completedAt" IS NULL
    )
    AND NOT EXISTS (
      SELECT 1 FROM box_checkpoint_state cp WHERE cp."boxId" = b.id AND cp."activeJobId" IS NOT NULL
    )
  ))`

// The Runner checks the same stopped native ID around export. Only its
// accepted receipt can authorize an error Box import or a secret grant.
export const MIGRATION_CURRENT = `
  b."runnerId" = m."sourceRunnerId" AND b."updatedAt" = m."updatedAt"
  AND ${MIGRATION_ELIGIBLE}
  AND (b.state <> 'error' OR m.state <> 'pending_import' OR (
    m.archive->>'sourceNativeId' <> ''
    AND m.archive->>'sourceBoxId' = b.id
    AND m.archive->>'checkpointId' = m."operationId"::text
    AND m.archive->>'exportJobId' = m."exportJobId"::text
    AND m.archive->>'arcPath' = m."arcPath"
  ))`
