import {
  DeleteObjectCommand,
  GetObjectCommand,
  HeadObjectCommand,
  PutObjectCommand,
  S3Client,
} from '@aws-sdk/client-s3'
import { ConfigService } from '@nestjs/config'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { PassThrough } from 'node:stream'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointArchiveStore } from './checkpoint-archive.store'

const fixture = readFileSync(
  resolve(__dirname, '../../../../runner/pkg/storage/testdata/s3-cold-refs.json'),
  'utf8',
).trim()
const pinned = JSON.parse(fixture).version as string
const bucket = 'checkpoint-tests'
const prefix = `s3://${bucket}/checkpoints/`
const key = 'checkpoints/org/capture/archive.boxlite'
const checkpoint = { organizationId: 'org', id: 'capture', arcPath: `s3://${bucket}/${key}` } as Checkpoint
const sidecar = `${key}.refs/${createHash('sha256').update(pinned).digest('hex')}/refs.json`
const missing = Object.assign(new Error('missing'), { name: 'NoSuchKey' })
const conflict = Object.assign(new Error('condition failed'), { $metadata: { httpStatusCode: 412 } })

describe('S3 checkpoint cold storage through the API', () => {
  let store: CheckpointArchiveStore
  let send: jest.SpyInstance
  let body: string | undefined
  let rev: number
  let puts: number
  let deletes: number
  let registerBeforeWrite: boolean
  let loseDeleteResponse: boolean
  let alwaysConflict: boolean
  beforeEach(() => {
    body = undefined
    rev = 0
    puts = 0
    deletes = 0
    registerBeforeWrite = false
    loseDeleteResponse = false
    alwaysConflict = false
    store = new CheckpointArchiveStore({
      get: (k: string) => (k === 'checkpoint' ? { archivePrefix: prefix } : { region: 'us-east-1' }),
    } as ConfigService)
    send = jest.spyOn(S3Client.prototype, 'send').mockImplementation(async (cmd) => {
      if (cmd instanceof HeadObjectCommand) return { VersionId: pinned }
      if (cmd instanceof GetObjectCommand) {
        expect(cmd.input).toMatchObject({ Bucket: bucket, Key: sidecar })
        if (body === undefined) throw missing
        const snapshot = body
        return {
          ETag: `"r${rev}"`,
          ContentLength: Buffer.byteLength(snapshot),
          Body: { transformToString: async () => snapshot },
        }
      }
      if (cmd instanceof PutObjectCommand) {
        expect(cmd.input.Key).toBe(sidecar)
        puts++
        if (alwaysConflict) throw conflict
        if (registerBeforeWrite) {
          registerBeforeWrite = false
          // The Go Runner wins the first conditional create with a cold hold.
          body = fixture
          rev = 1
          throw conflict
        }
        if (body === undefined) expect(cmd.input.IfNoneMatch).toBe('*')
        else expect(cmd.input.IfMatch).toBe(`"r${rev}"`)
        body = String(cmd.input.Body)
        rev++
        return {}
      }
      if (cmd instanceof DeleteObjectCommand) {
        expect(cmd.input).toEqual({ Bucket: bucket, Key: key, VersionId: pinned })
        expect(JSON.parse(body!)).toMatchObject({ original: false, cold: false, deleting: true })
        deletes++
        if (loseDeleteResponse) {
          loseDeleteResponse = false
          throw new Error('response lost')
        }
        return {}
      }
      throw new Error('unexpected command')
    })
  })
  afterEach(() => send.mockRestore())

  it('preserves the Go cold reference when it wins a conditional create', async () => {
    registerBeforeWrite = true
    const claim = await store.generation(checkpoint)
    await store.remove(checkpoint, claim)
    expect(JSON.parse(body!)).toEqual({ version: pinned, rev: 2, original: false, cold: true, deleting: false })
    await store.remove(checkpoint, claim)
    expect(puts).toBe(2)
    expect(deletes).toBe(0)
  })
  it('resumes an unconfirmed delete against the same data version', async () => {
    loseDeleteResponse = true
    const claim = await store.generation(checkpoint)
    await expect(store.remove(checkpoint, claim)).rejects.toMatchObject({ status: 503 })
    await store.remove(checkpoint, claim)
    expect(puts).toBe(1)
    expect(deletes).toBe(2)
  })
  it('hides exhausted conditions and preserves a corrupt reference record', async () => {
    const claim = await store.generation(checkpoint)
    alwaysConflict = true
    await expect(store.remove(checkpoint, claim)).rejects.toThrow('Checkpoint archive deletion failed')
    expect(puts).toBe(8)
    alwaysConflict = false
    body = '{"cold":false}'
    await expect(store.remove(checkpoint, claim)).rejects.toMatchObject({ status: 503 })
    expect(deletes).toBe(0)
  })
  it('closes an oversized reference response before attempting a mutation', async () => {
    const stream = new PassThrough()
    send.mockResolvedValueOnce({ ETag: '"oversized"', ContentLength: 8193, Body: stream })
    await expect(store.remove(checkpoint, 's3:' + pinned)).rejects.toMatchObject({ status: 503 })
    expect(stream.destroyed).toBe(true)
    expect(puts).toBe(0)
    expect(deletes).toBe(0)
  })
  it('fails closed on a missing version and checks the tenant before network access', async () => {
    send.mockResolvedValueOnce({ VersionId: 'null' })
    await expect(store.generation(checkpoint)).rejects.toMatchObject({ status: 503 })
    send.mockClear()
    await expect(
      store.remove({ ...checkpoint, organizationId: 'other' } as Checkpoint, 's3:' + pinned),
    ).rejects.toMatchObject({ status: 503 })
    expect(send).not.toHaveBeenCalled()
  })
})
