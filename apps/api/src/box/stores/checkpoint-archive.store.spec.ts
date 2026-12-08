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
  let store: CheckpointArchiveStore

  beforeEach(() => {
    jest.clearAllMocks()
    remove.mockReset().mockResolvedValue(undefined)
    getMetadata.mockReset().mockResolvedValue([{ generation: '41', metageneration: '2' }])
    setMetadata.mockReset().mockResolvedValue([{}])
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
    expect(file).toHaveBeenCalledWith('checkpoints/organization/checkpoint/archive.boxlite', { generation: '41' })
    expect(remove).toHaveBeenCalledWith({ ignoreNotFound: true, ifGenerationMatch: '41', ifMetagenerationMatch: '2' })
  })

  it('preserves a generation registered cold before deletion wins', async () => {
    remove.mockRejectedValueOnce({ code: 412 })
    getMetadata.mockResolvedValueOnce([{ generation: '41', metageneration: '2' }]).mockResolvedValueOnce([{
      generation: '41', metageneration: '3', temporaryHold: true,
      metadata: { 'boxlite-cold': '1', owner: 'external' },
    }])
    await store.remove(checkpoint, '41')
    expect(remove).toHaveBeenCalledTimes(1)
    expect(setMetadata).toHaveBeenCalledWith(
      { metadata: { 'boxlite-cold': '1', owner: 'external', 'boxlite-original': '0' } },
      { ifGenerationMatch: '41', ifMetagenerationMatch: '3' },
    )
  })

  it('leaves a replacement generation untouched when an original deletion races an upload', async () => {
    remove.mockRejectedValueOnce({ code: 412 })
    getMetadata.mockResolvedValueOnce([{ generation: '41', metageneration: '2' }]).mockResolvedValueOnce([{
      generation: '42', metageneration: '1', metadata: { 'boxlite-cold': '1' },
    }])
    await store.remove(checkpoint, '41')
    expect(remove).toHaveBeenCalledTimes(1)
    expect(setMetadata).not.toHaveBeenCalled()
    expect(file).toHaveBeenLastCalledWith('checkpoints/organization/checkpoint/archive.boxlite', { generation: '41' })
  })

  it('treats a missing or already released generation as a successful retry', async () => {
    getMetadata.mockRejectedValueOnce({ code: 404 }).mockResolvedValueOnce([{
      generation: '41', metageneration: '5', metadata: { 'boxlite-cold': '1', 'boxlite-original': '0' },
    }])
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

  it('returns a retryable failure without exposing internal object locations', async () => {
    remove.mockRejectedValue(new Error(checkpoint.arcPath))
    const error = await store.remove(checkpoint, '41').catch((error) => error)
    expect(error.getStatus()).toBe(503)
    expect(JSON.stringify(error.getResponse())).not.toContain('gs://')
  })
})
