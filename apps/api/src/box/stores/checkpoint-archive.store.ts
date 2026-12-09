// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Injectable, ServiceUnavailableException } from '@nestjs/common'
import { ConfigService } from '@nestjs/config'
import { S3Client } from '@aws-sdk/client-s3'
import { Checkpoint } from '../entities/checkpoint.entity'
import { checkpointConfig } from '../../config/checkpoint-config'
import { GCSCheckpointColdStore } from './gcs-checkpoint-cold.store'
import { S3CheckpointColdStore } from './s3-checkpoint-cold.store'

interface CheckpointColdStore {
  version(bucket: string, key: string): Promise<string | undefined>
  deleteSource(bucket: string, key: string, version: string): Promise<void>
}

/** The API owns the durable deletion claim. The backend owns reference updates and retries. */
@Injectable()
export class CheckpointArchiveStore {
  private readonly gcs = new GCSCheckpointColdStore()
  private s3?: S3CheckpointColdStore

  constructor(private readonly config: ConfigService) {}

  private location(checkpoint: Checkpoint) {
    const prefix = this.config.get<ReturnType<typeof checkpointConfig>>('checkpoint')?.archivePrefix
    if (!prefix || checkpoint.arcPath !== `${prefix}${checkpoint.organizationId}/${checkpoint.id}/archive.boxlite`)
      throw new ServiceUnavailableException('Checkpoint archive is outside the configured storage prefix')
    const match = /^(gs|s3):\/\/([^/]+)\/(.+)$/.exec(checkpoint.arcPath)
    if (!match) throw new ServiceUnavailableException('Checkpoint storage is not configured')
    return { scheme: match[1], bucket: match[2], key: match[3] }
  }

  private backend(scheme: string): CheckpointColdStore {
    if (scheme === 'gs') return this.gcs
    if (!this.s3) {
      const cfg = this.config.get('s3') ?? {}
      this.s3 = new S3CheckpointColdStore(
        new S3Client({
          region: cfg.region,
          endpoint: cfg.endpoint,
          forcePathStyle: Boolean(cfg.endpoint),
          ...(cfg.accessKey && cfg.secretKey
            ? { credentials: { accessKeyId: cfg.accessKey, secretAccessKey: cfg.secretKey } }
            : {}),
        }),
      )
    }
    return this.s3
  }

  // The existing claim uses '0' for absence. An S3 version is opaque and can
  // itself be '0', so namespace it on the way into that same durable column.
  async generation(checkpoint: Checkpoint): Promise<string> {
    const { scheme, bucket, key } = this.location(checkpoint)
    try {
      const id = await this.backend(scheme).version(bucket, key)
      if (id === undefined) return '0'
      return scheme === 's3' ? 's3:' + id : id
    } catch (cause) {
      throw this.unavailable(cause)
    }
  }

  async remove(checkpoint: Checkpoint, claim: string): Promise<void> {
    const { scheme, bucket, key } = this.location(checkpoint)
    if (claim === '0') return
    try {
      if (scheme === 's3' && !claim.startsWith('s3:')) throw new Error('Invalid S3 deletion claim')
      await this.backend(scheme).deleteSource(bucket, key, scheme === 's3' ? claim.slice(3) : claim)
    } catch (cause) {
      throw this.unavailable(cause)
    }
  }

  private unavailable(cause: unknown) {
    return new ServiceUnavailableException('Checkpoint archive deletion failed; retry deletion', { cause })
  }
}
