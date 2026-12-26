/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import axios from 'axios'
import { Logger } from '@nestjs/common'
import { JobDto, JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { Box } from '../entities/box.entity'
import { Job } from '../entities/job.entity'
import { RunnerState } from '../enums/runner-state.enum'
import { RunnerAdapterV2 } from './runnerAdapter.v2'

jest.mock('axios')
const post = axios.post as jest.Mock

const jobId = '00000000-0000-4000-8000-000000000001'

function directJob(): Job {
  const job = new Job({
    id: jobId,
    type: JobType.CREATE_BOX,
    status: JobStatus.IN_PROGRESS,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: 'box-1',
    payload: '{"image":"alpine","secretCredential":{"token":"private"}}',
    traceContext: { traceparent: '00-4bf92f3577b34da6c025ce3d2b9d1f-00f067aa0ba902b7-01' },
  })
  job.startedAt = new Date('2026-11-28T04:00:00.000Z')
  job.updatedAt = job.startedAt
  return job
}

function makeAdapter(
  options: { enabled?: boolean; capabilities?: string[]; state?: RunnerState; apiUrl?: string | null } = {},
) {
  const job = directJob()
  const jobService = {
    createJob: jest.fn().mockResolvedValue(job),
    notifyRunner: jest.fn().mockResolvedValue(undefined),
    updateJobStatus: jest.fn().mockResolvedValue(job),
    failJobWithoutCompletion: jest.fn().mockResolvedValue(job),
    markDirectCreateAccepted: jest.fn().mockResolvedValue(undefined),
    updateRunnerJobStatus: jest.fn(),
    pollJobs: jest.fn(),
    requeueDirectCreateJob: jest.fn().mockResolvedValue(true),
  }
  const jobRepository = { findOne: jest.fn(), manager: { transaction: jest.fn() } }
  const adapter = new RunnerAdapterV2({} as any, jobRepository as any, jobService as any)
  Object.assign(adapter, {
    config: {
      get: jest.fn((key: string) => key === 'runnerDirectCreate.enabled' && (options.enabled ?? true)),
    },
  })
  return { adapter, job, jobRepository, jobService }
}

async function initDirectRunner(adapter: RunnerAdapterV2, options: Parameters<typeof makeAdapter>[0] = {}) {
  await adapter.init({
    id: 'runner-1',
    state: options.state ?? RunnerState.READY,
    capabilities: options.capabilities ?? ['direct-create-v1'],
    apiUrl: options.apiUrl === undefined ? 'http://runner.internal:3003' : options.apiUrl,
    apiKey: 'runner-api-key',
  } as any)
}

describe('RunnerAdapterV2 direct CREATE_BOX dispatch', () => {
  it('resolves fresh per-box limits on create and cold start without changing allocation', async () => {
    const { adapter, jobService } = makeAdapter({ enabled: false })
    await initDirectRunner(adapter, { capabilities: ['box-resize'] })
    const box = Object.assign(new Box('us', 'test'), { cpu: 1, memoryMib: 512, organizationId: 'org-1' })
    const plan = { maxCpuPerBox: 8, maxMemoryPerBox: 32 }
    Object.assign(adapter, {
      organizationService: { findOne: () => ({ id: box.organizationId }) },
      organizationBoxLimits: { resolve: () => plan },
    })
    await adapter.createBox(box, 'alpine')
    plan.maxCpuPerBox = 16
    plan.maxMemoryPerBox = 64
    await adapter.startBox(box.id, 'token', {}, box)
    expect(jobService.createJob.mock.calls[0][5]).toMatchObject({
      cpuQuota: 1,
      memoryQuota: 0.5,
      bootLimits: { cpus: 8, memoryMib: 32768 },
    })
    expect(jobService.createJob.mock.calls[1][5].bootLimits).toEqual({ cpus: 16, memoryMib: 65536 })
  })

  beforeEach(() => {
    post.mockReset().mockResolvedValue({ status: 202 })
    // The automock drops axios's own guard; restore the real check on the payload flag.
    ;(axios.isAxiosError as unknown as jest.Mock).mockImplementation(
      (error: unknown) => (error as { isAxiosError?: boolean })?.isAxiosError === true,
    )
  })

  it.each([
    ['the global switch is off', { enabled: false }],
    ['the runner does not declare direct-create-v1', { capabilities: ['filestore'] }],
    ['the runner is not ready', { state: RunnerState.UNRESPONSIVE }],
    ['the runner has no API URL', { apiUrl: null }],
  ])('retains the original job-only path when %s', async (_label, options) => {
    const { adapter, jobService } = makeAdapter(options)
    await initDirectRunner(adapter, options)

    await adapter.createBox({ id: 'box-1' } as any, 'alpine')

    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ image: 'alpine' }),
    )
    expect(post).not.toHaveBeenCalled()
  })

  it('leaves an extended dispatch reserved until the runner itself acknowledges it', async () => {
    const { adapter, job, jobService } = makeAdapter()
    await initDirectRunner(adapter, { capabilities: ['direct-create-v1', 'extended-outbound'] })
    Object.assign(adapter, { runner: { ...(adapter as any).runner, apiVersion: '2' } })
    job.payload = JSON.stringify({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } })
    await adapter.createBox({ id: 'box-1', outboundEnabled: true, outboundDenyNet: ['example.com'] } as any, 'alpine')
    expect(post).toHaveBeenCalledTimes(1)
    expect(jobService.markDirectCreateAccepted).not.toHaveBeenCalled()
    const payload = jobService.createJob.mock.calls[0][5]
    expect(payload).toMatchObject({ outbound: { mode: 'enabled', allow_net: [], deny_net: ['example.com'] } })
    expect(payload).not.toHaveProperty('outboundEnabled')
  })

  it('creates IN_PROGRESS once and dispatches the same complete local Job without polling or notifying', async () => {
    const { adapter, job, jobRepository, jobService } = makeAdapter()
    await initDirectRunner(adapter)

    await adapter.createBox({ id: 'box-1' } as any, 'alpine')

    expect(jobService.createJob).toHaveBeenCalledTimes(1)
    expect(jobService.createJob).toHaveBeenCalledWith(
      null,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ image: 'alpine' }),
      { direct: true },
    )
    expect(post).toHaveBeenCalledWith(
      `http://runner.internal:3003/internal/jobs/${jobId}/direct-create`,
      new JobDto(job),
      expect.objectContaining({
        headers: { Authorization: 'Bearer runner-api-key' },
        timeout: expect.any(Number),
        maxRedirects: 0,
      }),
    )
    expect(jobService.markDirectCreateAccepted).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(post.mock.calls[0][1]).toEqual(
      expect.objectContaining({
        id: jobId,
        type: JobType.CREATE_BOX,
        status: JobStatus.IN_PROGRESS,
        resourceType: ResourceType.BOX,
        resourceId: 'box-1',
        payload: job.payload,
        traceContext: job.traceContext,
      }),
    )
    expect(jobService.notifyRunner).not.toHaveBeenCalled()
    expect(jobService.pollJobs).not.toHaveBeenCalled()
    expect(jobRepository.findOne).not.toHaveBeenCalled()
  })

  it.each([
    {
      label: 'the runner answers 503 while refusing new work',
      code: 'HTTP_503',
      stub: () => post.mockResolvedValue({ status: 503 }),
    },
    {
      label: 'a proxy answers 404 for the rolled-back route',
      code: 'HTTP_404',
      stub: () => post.mockResolvedValue({ status: 404 }),
    },
    {
      label: 'the runner answers 503 through an axios error',
      code: 'HTTP_503',
      stub: () =>
        post.mockRejectedValue(
          Object.assign(new Error('Request failed with status code 503'), {
            isAxiosError: true,
            code: 'ERR_BAD_RESPONSE',
            response: { status: 503 },
          }),
        ),
    },
    {
      label: 'a proxy answers 404 through an axios error',
      code: 'HTTP_404',
      stub: () =>
        post.mockRejectedValue(
          Object.assign(new Error('Request failed with status code 404'), {
            isAxiosError: true,
            code: 'ERR_BAD_REQUEST',
            response: { status: 404 },
          }),
        ),
    },
  ])('returns the accepted job to PENDING when $label', async ({ code, stub }) => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    stub()
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    await adapter.createBox({ id: 'box-1' } as any, 'alpine')

    // The intake provably registered nothing, so the long-poll chain takes over.
    expect(jobService.requeueDirectCreateJob).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(jobService.notifyRunner).toHaveBeenCalledWith('runner-1', jobId)
    expect(jobService.failJobWithoutCompletion).not.toHaveBeenCalled()
    // The requeue itself clears the direct-dispatching state.
    expect(jobService.markDirectCreateAccepted).not.toHaveBeenCalled()
    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_fallback',
        jobId,
        runnerId: 'runner-1',
        code,
      }),
      expect.stringContaining('long-poll'),
    )
    warn.mockRestore()
  })

  it('keeps the accepted IN_PROGRESS job untouched when the dispatch outcome stays unknown', async () => {
    const { adapter, job, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockRejectedValue(
      Object.assign(new Error('socket hang up after the request was sent'), { isAxiosError: true, code: 'ECONNRESET' }),
    )
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    // The request left this process: the runner may already be executing, so the
    // Box advances to CREATING and the callback or the sweep converges the job.
    await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

    expect(job.status).toBe(JobStatus.IN_PROGRESS)
    // Ambiguous outcomes still leave the direct-dispatching state: a restart
    // replays the row like any other IN_PROGRESS job.
    expect(jobService.markDirectCreateAccepted).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(jobService.notifyRunner).not.toHaveBeenCalled()
    expect(jobService.failJobWithoutCompletion).not.toHaveBeenCalled()
    expect(jobService.updateRunnerJobStatus).not.toHaveBeenCalled()
    expect(jobService.requeueDirectCreateJob).not.toHaveBeenCalled()
    expect(jobService.createJob).toHaveBeenCalledTimes(1)
    // Only safe scalars are logged: the raw AxiosError carries the runner
    // Authorization header and the serialized job payload with its secrets.
    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_unknown',
        jobId,
        runnerId: 'runner-1',
        code: 'ECONNRESET',
        errorName: 'Error',
      }),
      expect.stringContaining('IN_PROGRESS'),
    )
    warn.mockRestore()
  })

  it('never logs the runner credential or job payload when the outcome is unknown', async () => {
    const { adapter } = makeAdapter()
    await initDirectRunner(adapter)
    // A real AxiosError carries the request config: the Authorization header
    // and the serialized JobDto with its secretCredential.
    post.mockRejectedValue(
      Object.assign(new Error('timeout of 10000ms exceeded'), {
        isAxiosError: true,
        code: 'ECONNABORTED',
        config: {
          headers: { Authorization: 'Bearer runner-api-key' },
          data: JSON.stringify({ id: jobId, payload: '{"secretCredential":{"token":"private"}}' }),
        },
      }),
    )
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    await adapter.createBox({ id: 'box-1' } as any, 'alpine')

    const logged = JSON.stringify(warn.mock.calls)
    expect(logged).not.toContain('Bearer runner-api-key')
    expect(logged).not.toContain('secretCredential')
    expect(logged).not.toContain('private')
    warn.mockRestore()
  })

  it('dispatches a secret-bearing job only after its transaction commits', async () => {
    const { adapter, job, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    let committed = false
    let issued = false
    const manager = { id: 'transaction-manager' }
    const jobRepository = {
      manager: {
        transaction: jest.fn(async (callback: (manager: unknown) => Promise<Job>) => {
          const result = await callback(manager)
          committed = true
          return result
        }),
      },
    }
    Object.assign(adapter, {
      jobRepository,
      credentials: {
        issue: jest.fn(async () => {
          expect(committed).toBe(false)
          issued = true
          return { token: 'private' }
        }),
      },
      config: {
        get: jest.fn((key: string) => key === 'secretServer.enabled' || key === 'runnerDirectCreate.enabled'),
      },
    })
    jobService.createJob.mockImplementation(async (_manager, _type, _runner, _resource, _resourceId, payload) => {
      expect(issued).toBe(true)
      expect(committed).toBe(false)
      job.payload = JSON.stringify(payload)
      return job
    })
    let postAfterCommit: boolean | undefined
    post.mockImplementation(async () => {
      // Capture, don't assert: a Jest failure thrown inside this mock would be
      // swallowed by postDirectCreate as an unknown outcome, so the test could
      // pass without this line ever having run.
      postAfterCommit = committed
      return { status: 202 }
    })

    await adapter.createBox(
      { id: 'box-1', organizationId: 'org-1', secrets: [{ secretId: 'secret-1', name: 'registry' }] } as any,
      'alpine',
    )

    expect(postAfterCommit).toBe(true)
    expect(jobRepository.manager.transaction).toHaveBeenCalledTimes(1)
    expect(jobService.createJob).toHaveBeenCalledWith(
      manager,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ secretCredential: { token: 'private' } }),
      { direct: true },
    )
    expect(jobService.notifyRunner).not.toHaveBeenCalled()
    expect(post).toHaveBeenCalledTimes(1)
  })

  it('fails the dispatch with a sanitized error when the runner answers with a rejection', async () => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockResolvedValue({ status: 200 })

    const error = (await adapter.createBox({ id: 'box-1' } as any, 'alpine').catch((e: unknown) => e)) as Error

    // The error reaches the tenant-visible box error reason, so it carries no
    // internal identifiers; the cause stays a plain Error for the same reason.
    expect(error.message).toBe('Direct CREATE_BOX dispatch rejected by the runner')
    expect(error.message).not.toContain(jobId)
    expect((error.cause as Error).message).toBe('Runner returned HTTP 200')
    expect((error.cause as any).config).toBeUndefined()
    // The job is FAILED without completion handling, so the sync loop's catch
    // stays the single writer of the Box error state and its lock.
    expect(jobService.failJobWithoutCompletion).toHaveBeenCalledWith(jobId, 'Runner returned HTTP 200')
    expect(jobService.markDirectCreateAccepted).not.toHaveBeenCalled()
  })

  // The shape axios rejects with for a non-2xx answer. Its config carries the
  // runner Authorization header and the serialized job payload.
  function axiosRejection(status: number, code = 'ERR_BAD_RESPONSE'): Error {
    return Object.assign(new Error(`Request failed with status code ${status}`), {
      isAxiosError: true,
      code,
      config: { headers: { Authorization: 'Bearer runner-api-key' }, data: '{"secretCredential":{"token":"private"}}' },
      response: { status },
    })
  }

  it.each([
    ['HTTP 500', axiosRejection(500), /HTTP 500/],
    ['HTTP 401', axiosRejection(401, 'ERR_BAD_REQUEST'), /HTTP 401/],
    ['HTTP 302 redirect (never followed)', axiosRejection(302), /HTTP 302/],
  ])('fails the unaccepted job without completion handling on %s', async (_label, failure, expected) => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockRejectedValue(failure)

    const error = (await adapter.createBox({ id: 'box-1' } as any, 'alpine').catch((e: unknown) => e)) as Error

    expect(error.message).toBe('Direct CREATE_BOX dispatch rejected by the runner')
    // The error reaches the tenant-visible box error reason, so the cause must
    // be rebuilt from the status alone: the rejected AxiosError carries the
    // runner credential and the job payload in its config.
    expect(error.cause).toBeInstanceOf(Error)
    expect(axios.isAxiosError(error.cause)).toBe(false)
    expect((error.cause as Error).message).toMatch(expected)
    expect(error.cause).not.toHaveProperty('config')
    expect(jobService.failJobWithoutCompletion).toHaveBeenCalledTimes(1)
    expect(jobService.failJobWithoutCompletion.mock.calls[0][0]).toBe(jobId)
    expect(jobService.failJobWithoutCompletion.mock.calls[0][1]).toMatch(expected)
    expect(jobService.updateJobStatus).not.toHaveBeenCalled()
    expect(jobService.markDirectCreateAccepted).not.toHaveBeenCalled()
    expect(jobService.notifyRunner).not.toHaveBeenCalled()
  })

  it.each([
    ['the intake answered 202', () => post.mockResolvedValue({ status: 202 }), 'on accepted job'],
    ['the outcome stayed ambiguous', () => post.mockResolvedValue({ status: 502 }), 'on ambiguous job'],
  ])(
    'resolves without failing the Box when clearing direct-dispatching fails after %s',
    async (_label, stub, logFragment) => {
      const { adapter, jobService } = makeAdapter()
      await initDirectRunner(adapter)
      stub()
      jobService.markDirectCreateAccepted.mockRejectedValue(new Error('database unavailable'))
      const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

      // The runner owns the job: a transient DB error on the bookkeeping UPDATE
      // must not surface as a failed Box. The flag then stays set, which only
      // costs the replay that one row; the callback or the sweep still converges it.
      await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

      expect(jobService.markDirectCreateAccepted).toHaveBeenCalledWith(jobId, 'runner-1')
      expect(jobService.failJobWithoutCompletion).not.toHaveBeenCalled()
      expect(jobService.requeueDirectCreateJob).not.toHaveBeenCalled()
      expect(warn).toHaveBeenCalledWith(expect.stringContaining(`Could not clear direct-dispatching ${logFragment}`))
      warn.mockRestore()
    },
  )

  it('resolves without failing the Box when persisting the rejection fails', async () => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockResolvedValue({ status: 500 })
    jobService.failJobWithoutCompletion.mockRejectedValue(new Error('database unavailable'))
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    // A Box ERROR over an IN_PROGRESS job would recreate the
    // IDX_UNIQUE_INCOMPLETE_JOB delete block; the callback or the sweep owns
    // convergence instead.
    await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_rejected',
        jobId,
        runnerId: 'runner-1',
      }),
      expect.stringContaining('Could not persist'),
    )
    warn.mockRestore()
  })

  it.each([
    {
      label: 'a gateway 502 answered while the runner executes',
      code: undefined,
      stub: () => post.mockResolvedValue({ status: 502 }),
    },
    {
      label: 'a gateway 504 answered while the runner executes',
      code: undefined,
      stub: () => post.mockResolvedValue({ status: 504 }),
    },
    {
      label: 'a gateway 502 answered through an axios error',
      code: 'ERR_BAD_RESPONSE',
      stub: () =>
        post.mockRejectedValue(
          Object.assign(new Error('Request failed with status code 502'), {
            isAxiosError: true,
            code: 'ERR_BAD_RESPONSE',
            response: { status: 502 },
          }),
        ),
    },
  ])('keeps the job in progress when $label', async ({ code, stub }) => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    stub()
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    // The proxy may answer after the runner accepted: the outcome is ambiguous,
    // so the job stays IN_PROGRESS instead of being failed or requeued.
    await adapter.createBox({ id: 'box-1' } as any, 'alpine')

    expect(jobService.failJobWithoutCompletion).not.toHaveBeenCalled()
    expect(jobService.requeueDirectCreateJob).not.toHaveBeenCalled()
    expect(jobService.notifyRunner).not.toHaveBeenCalled()
    expect(jobService.markDirectCreateAccepted).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_unknown',
        jobId,
        runnerId: 'runner-1',
        ...(code !== undefined ? { code } : {}),
      }),
      expect.stringContaining('IN_PROGRESS'),
    )
    warn.mockRestore()
  })

  it.each([
    ['a request timeout', 'ECONNABORTED'],
    ['a mid-flight connection reset', 'ECONNRESET'],
  ])('keeps the job in progress when %s leaves the outcome unknown', async (_label, code) => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    // The request left this process before the answer arrived: the runner may be executing.
    post.mockRejectedValue(Object.assign(new Error(`${code} after the request was sent`), { isAxiosError: true, code }))

    await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

    expect(jobService.markDirectCreateAccepted).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(jobService.failJobWithoutCompletion).not.toHaveBeenCalled()
    expect(jobService.updateRunnerJobStatus).not.toHaveBeenCalled()
    expect(jobService.requeueDirectCreateJob).not.toHaveBeenCalled()
    expect(jobService.notifyRunner).not.toHaveBeenCalled()
  })

  it.each([
    ['a refused connection', 'ECONNREFUSED'],
    ['an unresolvable runner host', 'ENOTFOUND'],
    ['an unroutable runner host', 'EHOSTUNREACH'],
    ['a failed TLS handshake', 'EPROTO'],
    ['an expired runner certificate', 'CERT_HAS_EXPIRED'],
    ['a not-yet-valid runner certificate', 'CERT_NOT_YET_VALID'],
    ['a self-signed runner certificate', 'DEPTH_ZERO_SELF_SIGNED_CERT'],
    ['an untrusted certificate chain', 'SELF_SIGNED_CERT_IN_CHAIN'],
    ['a locally untrusted issuer', 'UNABLE_TO_GET_ISSUER_CERT_LOCALLY'],
    ['an unverifiable certificate', 'UNABLE_TO_VERIFY_LEAF_SIGNATURE'],
    ['a certificate hostname mismatch', 'ERR_TLS_CERT_ALTNAME_INVALID'],
  ])('falls back to the long-poll chain when the connection cannot be established on %s', async (_label, code) => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockRejectedValue(Object.assign(new Error(`connect ${code}`), { isAxiosError: true, code }))
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    await adapter.createBox({ id: 'box-1' } as any, 'alpine')

    expect(jobService.requeueDirectCreateJob).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(jobService.notifyRunner).toHaveBeenCalledWith('runner-1', jobId)
    expect(jobService.updateJobStatus).not.toHaveBeenCalled()
    expect(jobService.updateRunnerJobStatus).not.toHaveBeenCalled()
    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_fallback',
        jobId,
        runnerId: 'runner-1',
        code,
      }),
      expect.stringContaining('long-poll'),
    )
    warn.mockRestore()
  })

  it('resolves when the requeue loses the job to another transition', async () => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockRejectedValue(
      Object.assign(new Error('connect ECONNREFUSED'), { isAxiosError: true, code: 'ECONNREFUSED' }),
    )
    jobService.requeueDirectCreateJob.mockResolvedValue(false)
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    // The job left IN_PROGRESS underneath us, so a terminal transition or the
    // sweep owns it; the Box still advances to CREATING.
    await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

    expect(jobService.notifyRunner).not.toHaveBeenCalled()
    expect(jobService.updateJobStatus).not.toHaveBeenCalled()
    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_fallback',
        jobId,
        runnerId: 'runner-1',
      }),
      expect.stringContaining('could not return to PENDING'),
    )
    warn.mockRestore()
  })

  it('resolves when the requeue itself fails', async () => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockRejectedValue(
      Object.assign(new Error('connect ECONNREFUSED'), { isAxiosError: true, code: 'ECONNREFUSED' }),
    )
    jobService.requeueDirectCreateJob.mockRejectedValue(new Error('database unavailable'))
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_fallback',
        jobId,
        runnerId: 'runner-1',
        err: expect.any(Error),
      }),
      expect.stringContaining('Could not requeue'),
    )
    warn.mockRestore()
  })

  it('resolves through the notify failure after a successful requeue', async () => {
    const { adapter, jobService } = makeAdapter()
    await initDirectRunner(adapter)
    post.mockRejectedValue(
      Object.assign(new Error('connect ECONNREFUSED'), { isAxiosError: true, code: 'ECONNREFUSED' }),
    )
    jobService.notifyRunner.mockRejectedValue(new Error('redis unavailable'))
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)

    // The PENDING row alone lets the next poll claim the job from the database.
    await expect(adapter.createBox({ id: 'box-1' } as any, 'alpine')).resolves.toBeUndefined()

    expect(jobService.requeueDirectCreateJob).toHaveBeenCalledWith(jobId, 'runner-1')
    expect(warn).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.direct_create_fallback',
        jobId,
        runnerId: 'runner-1',
        err: expect.any(Error),
      }),
      expect.stringContaining('Could not notify'),
    )
    warn.mockRestore()
  })

  it('keeps a secret-bearing job on the long-poll path when the runner is not direct-capable', async () => {
    const { adapter, jobService } = makeAdapter({ capabilities: ['filestore'] })
    await initDirectRunner(adapter, { capabilities: ['filestore'] })
    const manager = { id: 'transaction-manager' }
    const jobRepository = {
      manager: { transaction: jest.fn(async (callback: (m: unknown) => Promise<Job>) => callback(manager)) },
    }
    Object.assign(adapter, {
      jobRepository,
      credentials: { issue: jest.fn().mockResolvedValue({ token: 'private' }) },
      config: { get: (key: string) => key === 'secretServer.enabled' },
    })

    await adapter.createBox(
      { id: 'box-1', organizationId: 'org-1', secrets: [{ secretId: 'secret-1', name: 'registry' }] } as any,
      'alpine',
    )

    expect(jobService.createJob).toHaveBeenCalledWith(
      manager,
      JobType.CREATE_BOX,
      'runner-1',
      ResourceType.BOX,
      'box-1',
      expect.objectContaining({ secretCredential: { token: 'private' } }),
    )
    expect(jobService.notifyRunner).toHaveBeenCalledWith('runner-1', jobId)
    expect(post).not.toHaveBeenCalled()
  })
})
