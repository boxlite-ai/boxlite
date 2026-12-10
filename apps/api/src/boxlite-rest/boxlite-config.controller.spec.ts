import { TypedConfigService } from '../config/typed-config.service'
import { BoxliteConfigController } from './boxlite-config.controller'

function createConfig(values: {
  checkpoint?: { archivePrefix?: string; enabled?: boolean; memoryEnabled?: boolean }
  objectStorageConfigured?: boolean
  filestoreSupported?: boolean
  filestoreInstanceCount?: number
  readOnlyEnabled?: boolean
  typedMountsEnabled?: boolean
  fileUploadChunksEnabled?: boolean
}) {
  return {
    get: (key: string) => {
      if (key === 'checkpoint.enabled') return values.checkpoint?.enabled
      if (key === 'checkpoint.memoryEnabled') return values.checkpoint?.memoryEnabled
      if (key === 'checkpoint.archivePrefix') return values.checkpoint?.archivePrefix
      if (key === 's3.endpoint') return values.objectStorageConfigured ? 'http://object-storage.test' : undefined
      if (key === 'volume.filestoreSupported') return values.filestoreSupported ?? true
      if (key === 'volume.readOnlyEnabled') return values.readOnlyEnabled
      if (key === 'volume.typedMountsEnabled') return values.typedMountsEnabled
      if (key === 'fileUploadChunksEnabled') return values.fileUploadChunksEnabled
      return undefined
    },
    getOrThrow: (key: string) => {
      if (key === 'volume.filestoreInstances')
        return {
          instances: Array(values.filestoreInstanceCount ?? 0)
            .fill('ml')
            .map((instance) => ({ instance, projectId: 'boxlite-dev', zone: 'us-east5-a' })),
        }
      throw new Error(`Unexpected configuration key: ${key}`)
    },
  } as TypedConfigService
}

describe('checkpoint capability discovery', () => {
  it.each([
    { archivePrefix: undefined, enabled: true, expected: false },
    { archivePrefix: 'gs://checkpoint-test/archives/', enabled: undefined, expected: false },
    { archivePrefix: 'gs://checkpoint-test/archives/', enabled: false, expected: false },
    { archivePrefix: 'gs://checkpoint-test/archives/', enabled: true, expected: true },
  ])('advertises checkpoint admission only after rollout: %j', ({ archivePrefix, enabled, expected }) => {
    const controller = new BoxliteConfigController(
      createConfig({ checkpoint: { archivePrefix, enabled }, objectStorageConfigured: true }),
    )
    expect(controller.getConfig().capabilities.checkpoints_enabled).toBe(expected)
    expect(controller.getConfig().capabilities.memory_checkpoints_enabled).toBe(false)
    expect(controller.getConfig().capabilities.import_enabled).toBe(false)
  })

  it.each([
    { enabled: true, memoryEnabled: true, archivePrefix: undefined, expected: false },
    { enabled: false, memoryEnabled: true, archivePrefix: 'gs://checkpoint-test/archives/', expected: false },
    { enabled: true, memoryEnabled: true, archivePrefix: 'gs://checkpoint-test/archives/', expected: true },
  ])('advertises memory checkpoints only when fully enabled: %j', ({ expected, ...checkpoint }) => {
    const controller = new BoxliteConfigController(createConfig({ checkpoint }))
    expect(controller.getConfig().capabilities.memory_checkpoints_enabled).toBe(expected)
  })
})

describe('volume storage capability discovery', () => {
  it.each([
    { objectStorageConfigured: false, filestoreInstanceCount: 0, objectExpected: false, filestoreExpected: false },
    { objectStorageConfigured: true, filestoreInstanceCount: 0, objectExpected: true, filestoreExpected: false },
    { objectStorageConfigured: false, filestoreInstanceCount: 2, objectExpected: false, filestoreExpected: true },
    {
      objectStorageConfigured: false,
      filestoreInstanceCount: 2,
      filestoreSupported: false,
      objectExpected: false,
      filestoreExpected: false,
    },
  ])(
    'advertises configured volume backends: %j',
    ({ objectStorageConfigured, filestoreInstanceCount, filestoreSupported, objectExpected, filestoreExpected }) => {
      const controller = new BoxliteConfigController(
        createConfig({ objectStorageConfigured, filestoreInstanceCount, filestoreSupported }),
      )

      expect(controller.getConfig().capabilities.object_storage_enabled).toBe(objectExpected)
      expect(controller.getConfig().capabilities.filestore_enabled).toBe(filestoreExpected)
    },
  )
})

describe('volume mount option capability discovery', () => {
  it.each([
    { readOnlyEnabled: undefined, typedMountsEnabled: undefined, expected: [false, false] },
    { readOnlyEnabled: true, typedMountsEnabled: false, expected: [true, false] },
    { readOnlyEnabled: false, typedMountsEnabled: true, expected: [false, true] },
    { readOnlyEnabled: true, typedMountsEnabled: true, expected: [true, true] },
  ])('advertises only explicitly enabled rollout flags: %j', ({ readOnlyEnabled, typedMountsEnabled, expected }) => {
    const controller = new BoxliteConfigController(createConfig({ readOnlyEnabled, typedMountsEnabled }))
    expect(controller.getConfig().capabilities.volume_read_only_enabled).toBe(expected[0])
    expect(controller.getConfig().capabilities.typed_mounts_enabled).toBe(expected[1])
  })
})

describe('exec capability discovery', () => {
  it('advertises sync_exec_enabled: true', () => {
    const controller = new BoxliteConfigController(createConfig({}))
    expect(controller.getConfig().capabilities.sync_exec_enabled).toBe(true)
  })
})

describe('file upload chunks capability discovery', () => {
  it.each([
    { fileUploadChunksEnabled: undefined, expected: false },
    { fileUploadChunksEnabled: false, expected: false },
    { fileUploadChunksEnabled: true, expected: true },
  ])('advertises file_upload_chunks_enabled only when enabled: %j', ({ fileUploadChunksEnabled, expected }) => {
    const controller = new BoxliteConfigController(createConfig({ fileUploadChunksEnabled }))
    expect(controller.getConfig().capabilities.file_upload_chunks_enabled).toBe(expected)
  })
})
