// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  DeleteObjectCommand,
  GetObjectCommand,
  HeadObjectCommand,
  PutObjectCommand,
  S3Client,
} from '@aws-sdk/client-s3'
import { createHash } from 'node:crypto'
import { Readable } from 'node:stream'

type Refs = { version: string; rev: number; original: boolean; cold: boolean; deleting: boolean }

function missing(cause: unknown): boolean {
  const e = cause as { name?: string }
  return ['NoSuchKey', 'NoSuchVersion', 'NotFound'].includes(e?.name ?? '')
}

function conflict(cause: unknown): boolean {
  const e = cause as { name?: string; $metadata?: { httpStatusCode?: number } }
  return e?.$metadata?.httpStatusCode === 412 || e?.name === 'ConditionalRequestConflict'
}

function decodeRefs(body: string, version: string): Refs {
  const r = JSON.parse(body) as Refs
  if (
    !r ||
    r.version !== version ||
    !Number.isSafeInteger(r.rev) ||
    r.rev < 1 ||
    typeof r.original !== 'boolean' ||
    typeof r.cold !== 'boolean' ||
    typeof r.deleting !== 'boolean' ||
    r.deleting !== (!r.original && !r.cold)
  ) {
    throw new Error('Invalid S3 checkpoint reference record')
  }
  return r
}

export class S3CheckpointColdStore {
  constructor(private readonly s3: S3Client) {}

  async version(bucket: string, key: string): Promise<string | undefined> {
    try {
      const result = await this.s3.send(new HeadObjectCommand({ Bucket: bucket, Key: key }))
      if (!result.VersionId || result.VersionId === 'null') throw new Error('Checkpoint bucket requires versioning')
      return result.VersionId
    } catch (cause) {
      if (missing(cause)) return undefined
      throw cause
    }
  }

  // The Runner conditionally updates this same per-version record. A terminal
  // record prevents a delayed retain from claiming bytes after their deletion.
  async deleteSource(bucket: string, key: string, version: string): Promise<void> {
    if (!version || version === 'null') throw new Error('Missing S3 object version')
    const target = { Bucket: bucket, Key: key, VersionId: version }
    const record = {
      Bucket: bucket,
      Key: `${key}.refs/${createHash('sha256').update(version).digest('hex')}/refs.json`,
    }
    for (let attempt = 0; attempt < 8; attempt++) {
      let state: Refs = { version, rev: 0, original: true, cold: false, deleting: false }
      let etag: string | undefined
      try {
        const reply = await this.s3.send(new GetObjectCommand(record))
        if (!reply.ETag || !reply.Body || reply.ContentLength === undefined || reply.ContentLength > 8192) {
          if (reply.Body instanceof Readable) reply.Body.destroy()
          throw new Error('Incomplete S3 reference record')
        }
        state = decodeRefs(await reply.Body.transformToString(), version)
        etag = reply.ETag
      } catch (cause) {
        if (!missing(cause)) throw cause
      }
      if (state.original) {
        if (state.rev === Number.MAX_SAFE_INTEGER) throw new Error('Reference revision exhausted')
        state = { ...state, rev: state.rev + 1, original: false, deleting: !state.cold }
        try {
          await this.s3.send(
            new PutObjectCommand({
              ...record,
              Body: JSON.stringify(state),
              ContentType: 'application/json',
              ...(etag ? { IfMatch: etag } : { IfNoneMatch: '*' }),
            }),
          )
        } catch (cause) {
          if (conflict(cause)) continue
          throw cause
        }
      }
      if (state.deleting) {
        try {
          await this.s3.send(new DeleteObjectCommand(target))
        } catch (cause) {
          if (!missing(cause)) throw cause
        }
      }
      return
    }
    throw new Error('Checkpoint source release could not converge')
  }
}
