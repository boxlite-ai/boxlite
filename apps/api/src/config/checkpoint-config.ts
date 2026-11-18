// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

export function checkpointConfig(env: NodeJS.ProcessEnv = process.env) {
  const flag = env.CHECKPOINTS_ENABLED?.trim()
  if (flag && flag !== 'true' && flag !== 'false') throw new Error('CHECKPOINTS_ENABLED must be true or false')
  const enabled = flag === 'true'
  const memoryFlag = env.MEMORY_CHECKPOINTS_ENABLED ?? 'false'
  if (memoryFlag !== 'true' && memoryFlag !== 'false')
    throw new Error('MEMORY_CHECKPOINTS_ENABLED must be true or false')
  const rawLimit = env.CHECKPOINT_MAX_PER_ORGANIZATION?.trim()
  const maxPerOrganization = rawLimit ? Number(rawLimit) : 10
  if ((rawLimit && !/^\d+$/.test(rawLimit)) || !Number.isSafeInteger(maxPerOrganization) || maxPerOrganization < 1) {
    throw new Error('CHECKPOINT_MAX_PER_ORGANIZATION must be a positive safe integer')
  }
  const raw = env.CHECKPOINT_ARCHIVE_PREFIX?.trim()
  if (!raw) {
    return { archivePrefix: undefined as string | undefined, maxPerOrganization, enabled: false, memoryEnabled: false }
  }
  const match = /^(gs|s3):\/\/([a-z0-9][a-z0-9._-]{1,61}[a-z0-9])(?:\/(.*))?$/.exec(raw)
  const suffix = match?.[3]?.replace(/\/+$/, '') ?? ''
  const segments = suffix ? suffix.split('/') : []
  if (
    !match ||
    (match[1] === 's3' && (match[2].includes('_') || match[2].includes('..'))) ||
    !segments.every((segment) => /^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(segment))
  ) {
    throw new Error(
      'CHECKPOINT_ARCHIVE_PREFIX must be gs://<bucket>/<prefix> or s3://<bucket>/<prefix> without empty or traversal segments',
    )
  }
  return {
    archivePrefix: `${match[1]}://${match[2]}/${segments.length ? segments.join('/') + '/' : ''}`,
    maxPerOrganization,
    enabled,
    memoryEnabled: enabled && memoryFlag === 'true',
  }
}
