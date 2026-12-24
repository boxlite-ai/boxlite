// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { Checkpoint, CheckpointArchive } from '../entities/checkpoint.entity'
import type { Box } from '../entities/box.entity'

export function checkpointPlatformEnv(box: Box, endpoint?: string): Record<string, string> {
  return {
    BOXLITE_BOX_ID: box.id,
    BOXLITE_ORGANIZATION_ID: box.organizationId,
    BOXLITE_REGION_ID: box.region,
    ...(endpoint?.trim() ? { BOXLITE_OTEL_ENDPOINT: endpoint.trim() } : {}),
  }
}

export function validateArchive(
  value: Record<string, unknown> | null,
  checkpoint: Pick<Checkpoint, 'id' | 'exportJobId' | 'sourceBoxId' | 'arcPath' | 'kind'>,
): CheckpointArchive | null {
  const kind = checkpoint.kind ?? 'disk'
  const reportedKind = value?.kind === undefined ? 'disk' : value.kind
  const memorySizeBytes = value?.memorySizeBytes
  if (
    !checkpoint.exportJobId ||
    !value ||
    value.checkpointId !== checkpoint.id ||
    value.exportJobId !== checkpoint.exportJobId ||
    value.sourceBoxId !== checkpoint.sourceBoxId ||
    value.arcPath !== checkpoint.arcPath ||
    reportedKind !== kind ||
    (kind === 'full'
      ? typeof memorySizeBytes !== 'number' || !Number.isSafeInteger(memorySizeBytes) || memorySizeBytes < 0
      : memorySizeBytes !== undefined) ||
    !Number.isSafeInteger(value.sizeBytes) ||
    (value.sizeBytes as number) <= 0 ||
    typeof value.sha256 !== 'string' ||
    !/^[0-9a-f]{64}$/.test(value.sha256) ||
    typeof value.pinnedImage !== 'string' ||
    !/^.+@sha256:[0-9a-f]{64}$/.test(value.pinnedImage)
  )
    return null
  return {
    checkpointId: checkpoint.id,
    exportJobId: checkpoint.exportJobId,
    sourceBoxId: checkpoint.sourceBoxId,
    arcPath: checkpoint.arcPath,
    sizeBytes: value.sizeBytes as number,
    sha256: value.sha256,
    pinnedImage: value.pinnedImage,
    kind,
    ...(typeof memorySizeBytes === 'number' ? { memorySizeBytes } : {}),
  }
}
