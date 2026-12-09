// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConfigService } from '@nestjs/config'
import { Storage } from '@google-cloud/storage'
import { CheckpointArchiveStore } from './checkpoint-archive.store'
import { Checkpoint } from '../entities/checkpoint.entity'

jest.mock('@google-cloud/storage', () => ({ Storage: jest.fn() }))

describe('Checkpoint archive deletion boundary', () => {
  const remove = jest.fn()
  const getMetadata = jest.fn()
  const setMetadata = jest.fn()
  const file = jest.fn(() => ({ delete: remove, getMetadata, setMetadata }))
  const bucket = jest.fn(() => ({ file }))
  const checkpoint = {
    organizationId: 'organization',
    id: 'checkpoint',
    arcPath: 'gs://checkpoint-tests/checkpoints/organization/checkpoint/archive.boxlite',
  } as Checkpoint
  let metadata: Record<string, string>
  let epoch: number
  let store: CheckpointArchiveStore

  beforeEach(() => {
    jest.clearAllMocks()
    remove.mockReset().mockResolvedValue(undefined)
    metadata = {}
    epoch = 2
    getMetadata
      .mockReset()
      .mockImplementation(async () => [{ generation: '41', metageneration: String(epoch), metadata: { ...metadata } }])
    setMetadata.mockReset().mockImplementation(async (update, conditions) => {
      expect(conditions).toMatchObject({
        generation: '41',
        ifGenerationMatch: '41',
        ifMetagenerationMatch: String(epoch),
      })
      metadata = { ...update.metadata }
      epoch++
      return [{ generation: '41', metageneration: String(epoch), metadata }]
    })
    ;(Storage as unknown as jest.Mock).mockImplementation(() => ({ bucket }))
    store = new CheckpointArchiveStore({
      get: () => ({ archivePrefix: 'gs://checkpoint-tests/checkpoints/' }),
    } as unknown as ConfigService)
  })

  it('observes the generation or records absence before making a deletion claim', async () => {
    expect(await store.generation(checkpoint)).toBe('41')
    getMetadata.mockRejectedValueOnce({ code: 404 })
    const absent = await store.generation(checkpoint)
    expect(absent).toBe('0')
    await store.remove(checkpoint, absent)
    expect(remove).not.toHaveBeenCalled()
    getMetadata.mockRejectedValueOnce({ code: 503 })
    await expect(store.generation(checkpoint)).rejects.toMatchObject({ status: 503 })
  })

  it('deletes the exact configured object and treats an already absent object as success', async () => {
    await store.remove(checkpoint, '41')
    expect(bucket).toHaveBeenCalledWith('checkpoint-tests')
    expect(file).toHaveBeenCalledWith('checkpoints/organization/checkpoint/archive.boxlite')
    expect(getMetadata).toHaveBeenCalledWith({ generation: '41' })
    expect(remove).toHaveBeenCalledWith({
      generation: '41',
      ignoreNotFound: true,
      ifGenerationMatch: '41',
      ifMetagenerationMatch: '3',
    })
  })

  it('preserves a generation registered cold before deletion wins', async () => {
    setMetadata.mockRejectedValueOnce({ code: 412 })
    getMetadata.mockResolvedValueOnce([{ generation: '41', metageneration: '2' }]).mockResolvedValueOnce([
      {
        generation: '41',
        metageneration: '3',
        temporaryHold: true,
        metadata: { 'boxlite-cold': '1', owner: 'external' },
      },
    ])
    epoch = 3
    await store.remove(checkpoint, '41')
    expect(remove).not.toHaveBeenCalled()
    expect(setMetadata).toHaveBeenCalledWith(
      { metadata: { 'boxlite-cold': '1', owner: 'external', 'boxlite-original': '0' } },
      { generation: '41', ifGenerationMatch: '41', ifMetagenerationMatch: '3' },
    )
  })

  it('leaves a replacement generation untouched when an original deletion races an upload', async () => {
    setMetadata.mockRejectedValueOnce({ code: 412 })
    getMetadata.mockResolvedValueOnce([{ generation: '41', metageneration: '2' }]).mockRejectedValueOnce({ code: 404 })
    await store.remove(checkpoint, '41')
    expect(remove).not.toHaveBeenCalled()
    expect(setMetadata).toHaveBeenCalledTimes(1)
    expect(getMetadata).toHaveBeenLastCalledWith({ generation: '41' })
  })

  it('treats a missing or already released generation as a successful retry', async () => {
    getMetadata.mockRejectedValueOnce({ code: 404 }).mockResolvedValueOnce([
      {
        generation: '41',
        metageneration: '5',
        metadata: { 'boxlite-cold': '1', 'boxlite-original': '0' },
      },
    ])
    await store.remove(checkpoint, '41')
    await store.remove(checkpoint, '41')
    expect(remove).not.toHaveBeenCalled()
    expect(setMetadata).not.toHaveBeenCalled()
  })

  it('refuses mismatched tenant, checkpoint, prefix and scheme before object access', async () => {
    for (const value of [
      { ...checkpoint, organizationId: 'other' },
      { ...checkpoint, id: 'other' },
      { ...checkpoint, arcPath: checkpoint.arcPath.replace('checkpoint-tests', 'another-bucket') },
      { ...checkpoint, arcPath: 'https://example.invalid/archive.boxlite' },
    ])
      await expect(store.remove(value, '41')).rejects.toMatchObject({ status: 503 })
    expect(bucket).not.toHaveBeenCalled()
  })

  it('records terminal state before an unconfirmed final GCS delete', async () => {
    remove.mockRejectedValueOnce({ code: 503 })
    await expect(store.remove(checkpoint, '41')).rejects.toMatchObject({ status: 503 })
    expect(metadata['boxlite-deleting']).toBe('1')
    expect(metadata['boxlite-original']).toBe('0')
    await store.remove(checkpoint, '41')
    expect(remove).toHaveBeenLastCalledWith({
      generation: '41',
      ignoreNotFound: true,
      ifGenerationMatch: '41',
      ifMetagenerationMatch: String(epoch),
    })
    expect(setMetadata).toHaveBeenCalledTimes(1)
  })

  it('preserves a foreign hold when releasing the last source reference', async () => {
    getMetadata.mockResolvedValueOnce([{ generation: '41', metageneration: '2', temporaryHold: true }])
    await expect(store.remove(checkpoint, '41')).rejects.toMatchObject({ status: 503 })
    expect(setMetadata).not.toHaveBeenCalled()
    expect(remove).not.toHaveBeenCalled()
  })

  it('returns a retryable failure without exposing internal object locations', async () => {
    remove.mockRejectedValue(new Error(checkpoint.arcPath))
    const error = await store.remove(checkpoint, '41').catch((error) => error)
    expect(error.getStatus()).toBe(503)
    expect(JSON.stringify(error.getResponse())).not.toContain('gs://')
  })
})
