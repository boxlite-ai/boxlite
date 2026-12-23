// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { NotFoundException } from '@nestjs/common'
import { isUUID } from 'class-validator'
import { EntityManager, In } from 'typeorm'
import type { TypedConfigService } from '../../config/typed-config.service'
import type { Box } from '../entities/box.entity'
import { Volume } from '../entities/volume.entity'
import { VolumeState } from '../enums/volume-state.enum'
import { appForEnvironment } from '../services/app-environment'
import type { FilestoreInstanceResolver } from '../services/filestore-instance.resolver'
import { resolveBoxVolumes } from './box-volume.util'
import { toRunnerVolumes } from './runner-volume-mount-options'

export interface MigrationBindings {
  volumes?: ReturnType<typeof toRunnerVolumes>
  volumeBackend?: string
  secretNames?: string[]
  secretServer?: boolean
}

export function migrationSecretBlock(box: Box, server: boolean): string | null {
  if (!box.secrets?.length) return null
  const names = new Set(box.secrets.map((s) => s.name))
  if (
    names.size !== box.secrets.length ||
    box.secrets.some(
      (s) =>
        !s.name ||
        !s.hosts?.length ||
        !Object.keys(s.headers ?? {}).length ||
        (server ? !isUUID(s.secretId) || s.value !== undefined : !s.value || s.secretId !== undefined),
    )
  )
    return 'Box secret bindings cannot be authorized for migration'
  return null
}

// A stored binding is an ID, never a selector. A name collision must not
// substitute a different volume for a missing or inaccessible row.
export async function ownsMigrationVolumes(em: EntityManager, box: Box): Promise<boolean> {
  if (!box.volumes?.length) return true
  const ids = box.volumes.map((v) => v.volumeId)
  if (!ids.every((id) => isUUID(id))) return false
  const volumes = await em.find(Volume, {
    where: { id: In(ids), organizationId: box.organizationId, state: VolumeState.READY },
  })
  if (volumes.some((v) => v.targetType === 'app')) {
    if (!box.environmentId || !box.appId) return false
    try {
      if ((await appForEnvironment(em, box.organizationId, box.environmentId)) !== box.appId) return false
    } catch (error) {
      if (error instanceof NotFoundException) return false
      throw error
    }
  }
  return box.volumes.every((mount) =>
    volumes.some(
      (volume) =>
        volume.id === mount.volumeId &&
        (volume.instance ?? null) === (mount.filestore?.instance ?? null) &&
        (volume.targetType === 'box' || volume.appId === box.appId),
    ),
  )
}

// Resolve host addresses before entering the migration transaction. The
// caller checks the Box version and volume authorization again at dispatch.
export async function migrationBindings(
  em: EntityManager,
  box: Box,
  config: TypedConfigService,
  resolver: FilestoreInstanceResolver,
): Promise<MigrationBindings | string | undefined> {
  if (!box.volumes?.length && !box.secrets?.length) return undefined
  const bindings: MigrationBindings = {}
  if (box.secrets?.length) {
    const server = !!config.get('secretServer.enabled')
    const block = migrationSecretBlock(box, server)
    if (block) return block
    bindings.secretNames = box.secrets.map((s) => s.name)
    bindings.secretServer = server
  }
  if (box.volumes?.length) {
    if (!(await ownsMigrationVolumes(em, box))) return 'Box volume is missing, unavailable or unauthorized'
    if (box.volumes.some((v) => !v.filestore)) bindings.volumeBackend = config.get('volume.storageBackend')
    try {
      bindings.volumes = toRunnerVolumes(await resolveBoxVolumes(box.volumes, resolver))
    } catch {
      return 'Cannot resolve the configured Filestore instance for migration'
    }
  }
  // Compare the wire representation on subsequent scans, including JSONB
  // round trips, which omit unset mount options.
  return JSON.parse(JSON.stringify(bindings))
}
