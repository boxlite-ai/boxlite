/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { JobType } from '../enums/job-type.enum'
import { JobStatus } from '../enums/job-status.enum'
import { Job } from '../entities/job.entity'
import { BoxState } from '../enums/box-state.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxStateWaiterService } from '../services/box-state-waiter.service'
import { sanitizeBoxError } from '../utils/sanitize-error.util'
import { RunnerAdapterV2 } from './runnerAdapter.v2'

describe('RunnerAdapterV2 createBox', () => {
  it('passes a committed Box snapshot into the conditional CREATE_BOX insert', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue({}) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1' } as any)
    const box = { id: 'box-snapshot', state: 'unknown', desiredState: 'started', pending: true }

    await adapter.createBox(box as any, 'base', undefined, { fenceCommittedSnapshot: true })

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-snapshot',
      expect.anything(),
      { boxSnapshot: box },
    )
  })

  it.each([0.125, 0.126, 1.001, 1.5, 16])('preserves %s CPUs in the create job', async (cpu) => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1' } as any)

    await adapter.createBox({ id: 'box-cpu', cpu } as any, 'base')

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-cpu',
      expect.objectContaining({ cpuQuota: cpu }),
    )
  })
  it.each([false, true])('forwards persisted guest privilege %s to the create job', async (privileged) => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1', supportsPrivileged: true } as any)

    await adapter.createBox({ id: 'box-1', image: 'base', privileged } as any, 'base')

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ privileged }),
    )
  })

  it.each([undefined, false])('rejects privileged create when runner support is %s', async (supportsPrivileged) => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1', supportsPrivileged } as any)

    await expect(adapter.createBox({ id: 'box-1', privileged: true } as any, 'base')).rejects.toThrow(
      'does not support privileged',
    )
    expect(jobService.createJob).not.toHaveBeenCalled()
  })

  it.each([undefined, [], ['gpu-passthrough']])(
    'rejects a filestore volume create when the runner declared capabilities %p',
    async (capabilities) => {
      const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
      const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
      Object.assign(adapter as any, {
        config: { get: () => false },
        runnerRepository: { findOne: jest.fn().mockResolvedValue({ id: 'runner-1', capabilities }) },
      })
      await adapter.init({ id: 'runner-1', capabilities } as any)

      await expect(
        adapter.createBox(
          {
            id: 'box-1',
            volumes: [
              {
                volumeId: 'vol-1',
                mountPath: '/data',
                filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
              },
            ],
          } as any,
          'base',
        ),
      ).rejects.toThrow('requires a runner with the filestore capability')
      expect(jobService.createJob).not.toHaveBeenCalled()
    },
  )

  it('uses the latest persisted capability instead of a stale scheduling snapshot', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const runnerRepository = {
      findOne: jest.fn().mockResolvedValue({ id: 'runner-1', capabilities: ['filestore'] }),
    }
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter as any, { config: { get: () => false }, runnerRepository })
    await adapter.init({ id: 'runner-1', capabilities: null } as any)

    await adapter.createBox(
      {
        id: 'box-1',
        volumes: [
          {
            volumeId: 'vol-1',
            mountPath: '/data',
            filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
          },
        ],
      } as any,
      'base',
    )

    expect(runnerRepository.findOne).toHaveBeenCalledWith({ where: { id: 'runner-1' }, cache: false })
    expect(jobService.createJob).toHaveBeenCalled()
  })

  it('returns capability diagnostics through the new-Box error response', async () => {
    const lastChecked = new Date('2026-11-14T02:00:00Z')
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter as any, {
      config: { get: () => false },
      runnerRepository: {
        findOne: jest.fn().mockResolvedValue({
          id: 'runner-1',
          state: 'ready',
          apiVersion: '2',
          appVersion: '0.13.1+abc123',
          capabilities: ['gpu-passthrough'],
          lastChecked,
        }),
      },
    })
    await adapter.init({ id: 'runner-1', capabilities: null } as any)

    const failure = await adapter
      .createBox(
        {
          id: 'box-1',
          volumes: [
            {
              volumeId: 'vol-1',
              mountPath: '/data',
              filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
            },
          ],
        } as any,
        'base',
      )
      .catch((error) => error)
    const { errorReason } = sanitizeBoxError(failure)
    const subscriber = { on: jest.fn(), subscribe: jest.fn().mockResolvedValue(undefined) }
    const waiter = new BoxStateWaiterService(
      {
        findOneByIdOrName: jest.fn().mockResolvedValue({
          id: 'box-1',
          state: BoxState.ERROR,
          errorReason,
        }),
      } as any,
      { duplicate: jest.fn(() => subscriber) } as any,
      { get: () => false } as never,
    )

    const response = await waiter.waitForStarted('box-1', 'org-1', 1).catch((error) => error)
    const body = response.getResponse()
    expect(body).toMatchObject({ boxId: 'box-1', code: 'internal' })
    for (const detail of [
      'runnerRecordFound=true',
      'runnerState=ready',
      'apiVersion=2',
      'appVersion=0.13.1+abc123',
      'capabilities=["gpu-passthrough"]',
      'volumeIds=["vol-1"]',
      'filestoreInstances=["ml-scratch"]',
      `lastChecked=${lastChecked.toISOString()}`,
      'lastHealthcheckAgeSeconds=',
      'No Box job was dispatched',
      'FILESTORE_CAPABILITY_MISSING',
    ]) {
      expect(body.message).toContain(detail)
    }
    expect(jobService.createJob).not.toHaveBeenCalled()
  })

  it('dispatches a filestore volume when the runner declared the capability', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter as any, {
      config: { get: () => false },
      runnerRepository: { findOne: jest.fn().mockResolvedValue({ id: 'runner-1', capabilities: ['filestore'] }) },
    })
    await adapter.init({ id: 'runner-1', capabilities: ['filestore'] } as any)

    await adapter.createBox(
      {
        id: 'box-1',
        volumes: [
          {
            volumeId: 'vol-1',
            mountPath: '/data',
            filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
          },
        ],
      } as any,
      'base',
    )

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({
        volumes: [
          expect.objectContaining({
            volumeId: 'vol-1',
            filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
          }),
        ],
      }),
    )
  })

  it('passes secrets through to the CREATE_BOX job payload', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1' } as any)

    const box = {
      id: 'box-1',
      image: 'base',
      osUser: 'boxlite',
      cpu: 1,
      gpu: 0,
      mem: 1,
      disk: 3,
      volumes: [],
      secrets: [
        {
          name: 'openai',
          value: 'sk-test',
          hosts: ['api.openai.com'],
          placeholder: '<BOXLITE_SECRET:openai>',
          headers: { 'x-api-key': '{value}' },
        },
      ],
      outboundEnabled: true,
      outboundAllowNet: undefined,
      authToken: undefined,
      organizationId: undefined,
      region: undefined,
    } as any

    await adapter.createBox(box, 'base')

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({
        secrets: [
          {
            name: 'openai',
            value: 'sk-test',
            hosts: ['api.openai.com'],
            placeholder: '<BOXLITE_SECRET:openai>',
            headers: { 'x-api-key': '{value}' },
          },
        ],
      }),
    )
  })

  it('forwards volume mount options in the CREATE_BOX job payload', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1' } as any)

    await adapter.createBox(
      {
        id: 'box-1',
        image: 'base',
        volumes: [
          {
            volumeId: 'volume-ro',
            mountPath: '/data',
            subpath: undefined,
            readOnly: true,
          },
          {
            volumeId: 'volume-subpath',
            mountPath: '/workspace',
            subpath: 'team/backend',
            readOnly: false,
          },
        ],
      } as any,
      'base',
    )

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({
        volumes: [
          { volumeId: 'volume-ro', mountPath: '/data', subpath: undefined, readOnly: true },
          { volumeId: 'volume-subpath', mountPath: '/workspace', subpath: 'team/backend', readOnly: false },
        ],
      }),
    )
  })

  /** The caller may pin a curated tag to the build this runner already has. */
  it('sends the image it is handed rather than the one on the box', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1' } as any)
    const pinned = `ghcr.io/boxlite-ai/boxlite-agent-base@sha256:${'a'.repeat(64)}`

    await adapter.createBox({ id: 'box-1', image: 'base' } as any, pinned)

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ image: pinned }),
    )
  })

  it('puts the outbound policy in the CREATE_BOX job payload as the enabled flag and entries', async () => {
    const jobService = { createJob: jest.fn().mockResolvedValue(undefined) } as any
    const adapter = new RunnerAdapterV2({} as any, {} as any, jobService)
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1' } as any)

    await adapter.createBox(
      {
        id: 'box-1',
        image: 'base',
        volumes: [],
        outboundEnabled: true,
        outboundAllowNet: ['api.openai.com'],
      } as any,
      'base',
    )

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ outboundEnabled: true, outboundAllowNet: ['api.openai.com'] }),
    )
    expect(jobService.createJob.mock.calls[0][5]).not.toHaveProperty('networkBlockAll')
  })
})

describe('RunnerAdapterV2 boxInfo', () => {
  const job = (status: JobStatus) =>
    new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
      status,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })

  function makeAdapter(boxState: BoxState, incompleteJob: Job | null, latestJob: Job | null) {
    const boxRepository = { findOne: jest.fn().mockResolvedValue({ id: 'box-1', state: boxState }) }
    // boxInfo reads the box's incomplete job first, then its latest job when
    // the first read answers null.
    const jobRepository = {
      findOne: jest
        .fn()
        .mockResolvedValueOnce(incompleteJob)
        .mockImplementation(() => latestJob),
    }
    const adapter = new RunnerAdapterV2(boxRepository as any, jobRepository as any, {} as any)
    adapter.init({ id: 'runner-1' } as any)
    return { adapter, boxRepository, jobRepository }
  }

  // A terminal FAILED create reports the box row's own state: the verdict is
  // durable in the job row, so the row is the source of truth. Fabricating
  // CREATING here parks a failed create in the start wait loop until the
  // fifteen-minute activity timeout buries the runner's real failure reason.
  it('recovers a failed extended start when the status write outlives the handler', async () => {
    const failed = job(JobStatus.FAILED)
    failed.type = JobType.START_BOX
    failed.payload = JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } })
    const { adapter } = makeAdapter(BoxState.STARTING, null, failed)
    await expect(adapter.boxInfo('box-1')).resolves.toMatchObject({ state: BoxState.ERROR })
  })

  it('reports the box row state for a terminal FAILED CREATE_BOX job', async () => {
    const { adapter } = makeAdapter(BoxState.ERROR, null, job(JobStatus.FAILED))

    await expect(adapter.boxInfo('box-1')).resolves.toMatchObject({ state: BoxState.ERROR })
  })

  it('keeps the box row transitional state while a FAILED create write is still landing', async () => {
    const { adapter } = makeAdapter(BoxState.CREATING, null, job(JobStatus.FAILED))

    await expect(adapter.boxInfo('box-1')).resolves.toMatchObject({ state: BoxState.CREATING })
  })

  it('keeps STARTED for a COMPLETED create and CREATING for an in-flight one', async () => {
    const completed = makeAdapter(BoxState.CREATING, null, job(JobStatus.COMPLETED))
    await expect(completed.adapter.boxInfo('box-1')).resolves.toMatchObject({ state: BoxState.STARTED })

    const inFlight = makeAdapter(BoxState.CREATING, job(JobStatus.IN_PROGRESS), null)
    await expect(inFlight.adapter.boxInfo('box-1')).resolves.toMatchObject({ state: BoxState.CREATING })
  })

  it.each([
    [JobType.START_BOX, BoxState.ERROR, BoxState.ERROR],
    [JobType.START_BOX, BoxState.STARTING, BoxState.STARTING],
    [JobType.STOP_BOX, BoxState.ERROR, BoxState.ERROR],
    [JobType.STOP_BOX, BoxState.STOPPING, BoxState.STOPPING],
  ])(
    'reports box.state (%s) for terminal FAILED %s instead of fabricating a transitional state',
    async (type, boxState, expected) => {
      const failed = job(JobStatus.FAILED)
      failed.type = type
      const { adapter } = makeAdapter(boxState, null, failed)

      await expect(adapter.boxInfo('box-1')).resolves.toMatchObject({ state: expected })
    },
  )
})
