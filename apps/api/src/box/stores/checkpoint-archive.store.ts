// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Injectable, ServiceUnavailableException } from '@nestjs/common'
import { ConfigService } from '@nestjs/config'
import { Storage } from '@google-cloud/storage'
import { Checkpoint } from '../entities/checkpoint.entity'
import { checkpointConfig } from '../../config/checkpoint-config'

/** Deletes only the immutable object assigned to this checkpoint's tenant. */
@Injectable()
export class CheckpointArchiveStore {
  private readonly storage = new Storage()

  constructor(private readonly config: ConfigService) {}

  private file(checkpoint: Checkpoint, generation?: string) {
    const prefix = this.config.get<ReturnType<typeof checkpointConfig>>('checkpoint')?.archivePrefix
    if (!prefix || checkpoint.arcPath !== `${prefix}${checkpoint.organizationId}/${checkpoint.id}/archive.boxlite`)
      throw new ServiceUnavailableException('Checkpoint archive is outside the configured storage prefix')
    const match = /^gs:\/\/([^/]+)\/(.+)$/.exec(checkpoint.arcPath)
    if (!match) throw new ServiceUnavailableException('Checkpoint storage is not configured')
    return this.storage.bucket(match[1]).file(match[2], generation ? { generation } : undefined)
  }

  /** Zero records that the object did not exist when deletion claimed the name. */
  async generation(checkpoint: Checkpoint): Promise<string> {
    try {
      const [object] = await this.file(checkpoint).getMetadata()
      if (!/^[1-9][0-9]*$/.test(String(object.generation))) throw new Error('Missing object generation')
      return String(object.generation)
    } catch (cause) {
      if ((cause as { code?: number })?.code === 404) return '0'
      throw this.unavailable(cause)
    }
  }

  async remove(checkpoint: Checkpoint, generation: string): Promise<void> {
    if (generation === '0') return
    if (!/^[1-9][0-9]*$/.test(generation)) throw this.unavailable(new Error('Invalid deletion generation'))
    const file = this.file(checkpoint, generation)
    for (let attempt = 0; attempt < 4; attempt++) {
      try {
        const [object] = await file.getMetadata()
        if (!object.generation || !object.metageneration) throw new Error('Missing object version')
        if (String(object.generation) !== generation) return
        const conditions = { ifGenerationMatch: generation, ifMetagenerationMatch: object.metageneration }
        if (object.metadata?.['boxlite-cold'] === '1') {
          if (object.metadata['boxlite-original'] !== '0')
            await file.setMetadata({ metadata: { ...object.metadata, 'boxlite-original': '0' } }, conditions)
        } else {
          await file.delete({ ignoreNotFound: true, ...conditions })
        }
        return
      } catch (cause) {
        const code = (cause as { code?: number } | null)?.code
        if (code === 404) return
        if (code !== 412 || attempt === 3) throw this.unavailable(cause)
      }
    }
  }

  private unavailable(cause: unknown) {
    return new ServiceUnavailableException('Checkpoint archive deletion failed; retry deletion', { cause })
  }
}
