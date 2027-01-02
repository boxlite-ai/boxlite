/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { BoxVolume, BoxVolumeFilestoreRef } from '../dto/box.dto'
import type { FilestoreInstanceResolver } from '../services/filestore-instance.resolver'

export async function resolveBoxVolumes(
  volumes: BoxVolume[],
  resolver: FilestoreInstanceResolver,
): Promise<BoxVolume[]> {
  if (!volumes?.length) return volumes
  return Promise.all(
    volumes.map(async (volume) => {
      const dispatch = boxVolumeForDispatch(volume)
      if (!volume.filestore) return dispatch
      const { instance } = volume.filestore
      const target = await resolver.resolve(instance, 'configured')
      return { ...dispatch, filestore: { instance, ...target } }
    }),
  )
}

/**
 * Canonicalizes spellings accepted by the old Runner `filepath.Join` path:
 * one trailing slash and "." components. Empty components and ".." survive so
 * validation still rejects them; an all-"." path becomes the whole volume,
 * matching the old join.
 */
export function normalizeLegacySubPath(subpath?: string): string | undefined {
  if (subpath == null || subpath === '' || typeof subpath !== 'string') {
    return subpath
  }
  if (subpath.startsWith('/') || subpath.endsWith('//')) {
    return subpath
  }

  const value = subpath.endsWith('/') ? subpath.slice(0, -1) : subpath
  return value
    .split('/')
    .filter((component) => component !== '.')
    .join('/')
}

export function boxVolumeForDispatch(volume: BoxVolume): BoxVolume {
  return {
    volumeId: volume.volumeId,
    mountPath: volume.mountPath,
    subpath: normalizeLegacySubPath(volume.subpath),
    readOnly: volume.readOnly,
    ...(volume.filestore ? { filestore: volume.filestore } : {}),
  }
}

export function boxVolumeForPublic(volume: BoxVolume): BoxVolume {
  return {
    ...boxVolumeForDispatch(volume),
    ...(volume.filestore ? { filestore: { instance: volume.filestore.instance } as BoxVolumeFilestoreRef } : {}),
  }
}
