// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Storage } from '@google-cloud/storage'

export class GCSCheckpointColdStore {
  private readonly storage = new Storage()

  async version(bucket: string, key: string): Promise<string | undefined> {
    try {
      const [object] = await this.storage.bucket(bucket).file(key).getMetadata()
      if (!/^[1-9][0-9]*$/.test(String(object.generation))) throw new Error('Missing object generation')
      return String(object.generation)
    } catch (error) {
      if ((error as { code?: number })?.code === 404) return undefined
      throw error
    }
  }

  async deleteSource(bucket: string, key: string, version: string): Promise<void> {
    if (!/^[1-9][0-9]*$/.test(version)) throw new Error('Invalid GCS generation')
    // File's generation constructor option coerces decimal strings to Number.
    // Request query parameters preserve the exact GCS int64 on the wire.
    const file = this.storage.bucket(bucket).file(key)
    const target = { generation: version }
    for (let attempt = 0; attempt < 8; attempt++) {
      try {
        const [object] = await file.getMetadata(target)
        if (String(object.generation) !== version || !object.metageneration)
          throw new Error('Unexpected GCS object version')
        const conditions = { ...target, ifGenerationMatch: version, ifMetagenerationMatch: object.metageneration }
        const metadata = object.metadata ?? {}
        if (metadata['boxlite-deleting'] === '1') {
          await file.delete({ ignoreNotFound: true, ...conditions })
          return
        }
        if (metadata['boxlite-cold'] === '1') {
          if (metadata['boxlite-original'] !== '0')
            await file.setMetadata({ metadata: { ...metadata, 'boxlite-original': '0' } }, conditions)
          return
        }
        if (object.temporaryHold) throw new Error('Checkpoint has a foreign temporary hold')
        await file.setMetadata(
          {
            metadata: { ...metadata, 'boxlite-original': '0', 'boxlite-cold': '0', 'boxlite-deleting': '1' },
          },
          conditions,
        )
      } catch (cause) {
        const code = (cause as { code?: number })?.code
        if (code === 404) return
        if (code !== 412) throw cause
      }
    }
    throw new Error('Checkpoint source release could not converge')
  }
}
