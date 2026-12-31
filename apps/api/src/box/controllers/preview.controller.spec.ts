import { ConflictException, NotFoundException } from '@nestjs/common'
import { PreviewController } from './preview.controller'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { ProxyGuard } from '../guards/proxy.guard'
import { BoxState } from '../enums/box-state.enum'
import { billingAdmission } from '../services/billing-admission'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { BoxReadinessError } from '../errors/box-readiness.error'
import { BoxService } from '../services/box.service'

describe('PreviewController private tunnel credential scope', () => {
  const otherOrganizationKey = {
    user: {
      userId: 'user-1',
      role: 'user',
      organizationId: 'other-org',
      apiKey: { organizationId: 'other-org', permissions: ['write:boxes'] },
    },
  }
  const jwt = { user: { userId: 'user-1', role: 'user' } }
  const failedDeletion = {
    id: 'box-1',
    organizationId: 'box-org',
    state: BoxState.ERROR,
    desiredState: BoxDesiredState.DESTROYED,
    failureCode: 'engine_unavailable',
    errorReason: 'Runner did not answer the deletion',
  }

  // The Box service's real lookup and refusal, over a row and a latest deletion job the test picks.
  function fixture(
    membership: object | null = { role: 'owner', assignedRoles: [] },
    row: object | null = { id: 'box-1', organizationId: 'box-org', state: BoxState.STARTED },
    deletionJob: { status: JobStatus } | null = null,
  ) {
    const redis = { get: jest.fn().mockResolvedValue(null), setex: jest.fn() }
    const memberships = {
      exists: jest.fn().mockResolvedValue(membership !== null),
      findOne: jest.fn().mockResolvedValue(membership),
    }
    const boxService = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: { findOne: jest.fn().mockResolvedValue(row) },
      jobRepository: { findOne: jest.fn().mockResolvedValue(deletionJob) },
    })
    const controller = new PreviewController(
      redis as never,
      boxService,
      memberships as never,
      null as never,
      { findOne: jest.fn().mockResolvedValue({ id: 'box-org' }) } as never,
      null as never,
      null as never,
      null as never,
    )
    return { controller, boxService }
  }

  it('rejects an API key for another organization even when its owner belongs to both', async () => {
    await expect(fixture().controller.hasBoxAccess(otherOrganizationKey as never, 'box-1')).rejects.toBeInstanceOf(
      NotFoundException,
    )
  })

  // A caller the Box is hidden from learns nothing about it: not that a deletion is running, nor why one failed.
  it.each([
    ['an API key for another organization', otherOrganizationKey, {}],
    ['a user who is no longer a member', jwt, null],
  ])('hides a Box whose deletion failed from %s', async (_caller, request, membership) => {
    const { controller, boxService } = fixture(membership, failedDeletion, { status: JobStatus.FAILED })

    await expect(controller.hasBoxAccess(request as never, 'box-1')).rejects.toMatchObject({ status: 404 })
    expect(boxService.jobRepository.findOne).not.toHaveBeenCalled()
  })

  it('keeps a failed deletion hidden from a current member without querying its job', async () => {
    const { controller, boxService } = fixture(undefined, failedDeletion, { status: JobStatus.FAILED })
    await expect(controller.hasBoxAccess(jwt as never, 'box-1')).rejects.toMatchObject({ status: 404 })
    expect(boxService.jobRepository.findOne).not.toHaveBeenCalled()
  })

  it('hides a destroyed Box from a member', async () => {
    const { controller } = fixture(undefined, { ...failedDeletion, state: BoxState.DESTROYED })

    await expect(controller.hasBoxAccess(jwt as never, 'box-1')).rejects.toMatchObject({ status: 404 })
  })

  // Reaching a tunnel needs membership only; creating one needs write:boxes.
  it('accepts a same-organization API key or read-only member without write:boxes', async () => {
    const readOnly = { role: 'member', assignedRoles: [] }
    const apiKey = {
      user: {
        userId: 'user-1',
        role: 'user',
        organizationId: 'box-org',
        apiKey: { organizationId: 'box-org', permissions: [] },
      },
    }
    await expect(fixture(readOnly).controller.hasBoxAccess(apiKey as never, 'box-1')).resolves.toBe(true)
    await expect(fixture(readOnly).controller.hasBoxAccess(jwt as never, 'box-1')).resolves.toBe(true)
  })

  it('rejects a user who is no longer a member', async () => {
    await expect(fixture(null).controller.hasBoxAccess(jwt as never, 'box-1')).rejects.toBeInstanceOf(NotFoundException)
  })
})

describe('PreviewController public tunnel check', () => {
  const access = jest.fn()
  const resolve = jest.fn()
  const resolveAppEnvironment = jest.fn()
  const controller = new PreviewController(
    null as never,
    null as never,
    null as never,
    { isPublicAccessAllowed: access, publicTunnelOwner: access } as never,
    null as never,
    null as never,
    null as never,
    { resolve, resolveAppEnvironment, resolveAppPreview: async () => null } as never,
  )

  beforeEach(() => {
    access.mockReset()
    resolve.mockReset()
    resolveAppEnvironment.mockReset()
  })

  it('keeps the domain lookup proxy-only and answers 404 for a name it will not forward', async () => {
    expect(Reflect.getMetadata('swagger/apiExcludeEndpoint', controller.resolveDomain)).toEqual({ disable: true })
    expect(Reflect.getMetadata('__guards__', controller.resolveDomain)).toEqual([CombinedAuthGuard, ProxyGuard])
    resolve.mockResolvedValueOnce(null).mockResolvedValueOnce({ type: 'box', box: 'box-1', port: 3000 })
    access.mockResolvedValue({ organizationId: 'org-1', activityExtendsLifetime: true })

    await expect(controller.resolveDomain('demo.app.test')).rejects.toBeInstanceOf(NotFoundException)
    expect(access).not.toHaveBeenCalled()
    await expect(controller.resolveDomain('demo.app.test')).resolves.toEqual({
      boxId: 'box-1',
      port: 3000,
      organizationId: 'org-1',
      activityExtendsLifetime: true,
    })
    expect(resolve).toHaveBeenCalledWith('demo.app.test')
    expect(access).toHaveBeenCalledWith('box-1', 3000)
  })

  it('keeps the proxy-only endpoint out of generated API clients', () => {
    expect(Reflect.getMetadata('swagger/apiExcludeEndpoint', controller.isPublicTunnelActive)).toEqual({
      disable: true,
    })
  })

  it('routes a live App environment through the App gateway without requiring a public Box tunnel', async () => {
    resolve.mockResolvedValue({ type: 'app', app: 'app-1', environment: 'env-main' })
    resolveAppEnvironment.mockResolvedValue('env-main')
    await expect(controller.resolveDomain('demo.app.test')).resolves.toEqual({ type: 'app', environmentId: 'env-main' })
    expect(resolveAppEnvironment).toHaveBeenCalledWith('app-1', 'env-main')
    expect(access).not.toHaveBeenCalled()
  })

  it('refuses App domains whose environment no longer exists', async () => {
    resolve.mockResolvedValue({ type: 'app', app: 'app-1', environment: 'env-main' })
    resolveAppEnvironment.mockRejectedValue(new NotFoundException('App environment not found'))
    await expect(controller.resolveDomain('demo.app.test')).rejects.toBeInstanceOf(NotFoundException)
    expect(access).not.toHaveBeenCalled()
  })

  it('refuses a bound domain when its target fails public access', async () => {
    resolve.mockResolvedValue({ type: 'box', box: 'box-1', port: 3000 })
    access.mockResolvedValue(false)

    await expect(controller.resolveDomain('demo.app.test')).rejects.toBeInstanceOf(NotFoundException)
    expect(access).toHaveBeenCalledWith('box-1', 3000)
  })

  it('propagates domain lookup and public access failures without returning a target', async () => {
    const failure = new Error('dependency unavailable')
    resolve.mockRejectedValueOnce(failure)
    await expect(controller.resolveDomain('demo.app.test')).rejects.toBe(failure)
    expect(access).not.toHaveBeenCalled()

    resolve.mockResolvedValue({ type: 'box', box: 'box-1', port: 3000 })
    access.mockRejectedValue(failure)
    await expect(controller.resolveDomain('demo.app.test')).rejects.toBe(failure)
  })

  it('accepts only an active public tunnel', async () => {
    access.mockResolvedValueOnce(false).mockResolvedValueOnce(true)

    await expect(controller.isPublicTunnelActive('box-1', 3000)).rejects.toBeInstanceOf(NotFoundException)
    await expect(controller.isPublicTunnelActive('box-1', 3000)).resolves.toBe(true)
    expect(access).toHaveBeenCalledWith('box-1', 3000)
  })
})

describe('PreviewController browser tunnel sessions', () => {
  it('rechecks current membership before accepting a signed user session', async () => {
    const memberships = { exists: jest.fn().mockResolvedValue(true) }
    const users = { findOne: jest.fn().mockResolvedValue({ id: 'user-1', role: 'user' }) }
    const tunnels = { access: jest.fn().mockResolvedValue({ id: 'tunnel-1', authGeneration: 1 }) }
    const boxService = Object.assign(Object.create(BoxService.prototype), {
      boxRepository: {
        findOne: jest.fn().mockResolvedValue({ id: 'box-1', organizationId: 'org-1', state: BoxState.STARTED }),
      },
    })
    const controller = new PreviewController(
      null as never,
      boxService,
      memberships as never,
      tunnels as never,
      null as never,
      null as never,
      users as never,
      null as never,
    )
    await expect(controller.tunnelAccess('box-1', 3000, { userId: 'user-1' })).resolves.toMatchObject({
      id: 'tunnel-1',
    })
    memberships.exists.mockResolvedValue(false)
    await expect(controller.tunnelAccess('box-1', 3000, { userId: 'user-1' })).rejects.toBeInstanceOf(NotFoundException)
    expect(tunnels.access).toHaveBeenCalledTimes(1)
    expect(users.findOne).toHaveBeenCalledTimes(2)
  })
})

describe('PreviewController ensure-ready', () => {
  const box = { id: 'box-1', organizationId: 'org-1', autoResume: true, state: BoxState.STOPPED }
  const organization = { id: 'org-1', suspended: false }
  let calls: string[]
  let boxService: { findOne: jest.Mock; updateLastActivityAt: jest.Mock }
  let organizationService: { findOne: jest.Mock }
  let autoResume: { ensureReady: jest.Mock }
  let controller: PreviewController

  beforeEach(() => {
    calls = []
    boxService = {
      findOne: jest.fn().mockResolvedValue(box),
      updateLastActivityAt: jest.fn(async () => {
        calls.push('activity')
      }),
    }
    organizationService = { findOne: jest.fn().mockResolvedValue(organization) }
    autoResume = {
      ensureReady: jest.fn(async () => {
        calls.push('ensureReady')
      }),
    }
    controller = new PreviewController(
      null as never,
      boxService as never,
      null as never,
      null as never,
      organizationService as never,
      autoResume as never,
      null as never,
      null as never,
    )
  })

  it('is proxy-only and kept out of generated API clients', () => {
    expect(Reflect.getMetadata('swagger/apiExcludeEndpoint', controller.ensureReady)).toEqual({ disable: true })
    expect(Reflect.getMetadata('__guards__', controller.ensureReady)).toEqual([CombinedAuthGuard, ProxyGuard])
  })

  it('records activity, then wakes the box with the organization that owns it', async () => {
    await controller.ensureReady('box-1')

    expect(calls).toEqual(['activity', 'ensureReady'])
    expect(organizationService.findOne).toHaveBeenCalledWith('org-1')
    expect(autoResume.ensureReady).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'box-1' }),
      organization,
      undefined,
      {
        requestedAt: expect.any(Date),
        monotonicStart: expect.any(Number),
      },
      false,
      'ensure_ready',
    )
  })

  describe('with a negative organization balance', () => {
    beforeEach(() => billingAdmission.replace([organization.id]))
    afterEach(() => billingAdmission.replace([]))

    it.each([
      [BoxState.STOPPED, 'started'],
      [BoxState.STARTED, 'stopped'],
    ])('refuses to wake a %s Box with desired state %s', async (state, desiredState) => {
      boxService.findOne.mockResolvedValue({ ...box, state, desiredState })
      await expect(controller.ensureReady(box.id)).rejects.toMatchObject({ response: { code: 'insufficient_balance' } })
      expect(calls).toEqual([])
    })

    it('reports a running Box ready without extending its lifetime', async () => {
      boxService.findOne.mockResolvedValue({ ...box, state: BoxState.STARTED, desiredState: 'started' })
      await expect(controller.ensureReady(box.id)).resolves.toBeUndefined()
      expect(calls).toEqual([])
    })

    it('finishes an active replacement without recording visitor activity', async () => {
      await controller.ensureReady(box.id, { headers: { 'x-boxlite-active-replacement': '1' } })
      expect(autoResume.ensureReady).toHaveBeenCalledWith(
        box,
        organization,
        undefined,
        expect.any(Object),
        true,
        'ensure_ready',
      )
      expect(boxService.updateLastActivityAt).not.toHaveBeenCalled()
    })

    it('returns internal 400 not_found for a DESTROYED box ahead of 403 insufficient_balance', async () => {
      boxService.findOne.mockResolvedValue({
        ...box,
        state: BoxState.DESTROYED,
        desiredState: BoxDesiredState.DESTROYED,
      })
      await expect(controller.ensureReady(box.id)).rejects.toMatchObject({
        status: 400,
        response: { code: 'not_found', boxId: box.id },
      })
      expect(calls).toEqual([])
    })

    it.each([
      ['retryable VM timeout', 'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)'],
      ['non-retryable failure', 'Image pull failed'],
    ])(
      'returns 403 insufficient_balance for an ERROR box (%s) before readiness refusal or retry',
      async (_label, errorReason) => {
        boxService.findOne.mockResolvedValue({
          ...box,
          state: BoxState.ERROR,
          desiredState: BoxDesiredState.STARTED,
          errorReason,
        })
        await expect(controller.ensureReady(box.id)).rejects.toMatchObject({
          status: 403,
          response: { code: 'insufficient_balance' },
        })
        expect(calls).toEqual([])
      },
    )
  })

  it('refuses to wake a box that disabled auto-resume, without recording activity', async () => {
    boxService.findOne.mockResolvedValue({ ...box, autoResume: false })

    await expect(controller.ensureReady('box-1')).rejects.toMatchObject({ status: 409, response: { code: 'stopped' } })
    expect(calls).toEqual([])
  })

  it('lets the proxy keep polling a started box, such as one paused for a snapshot, even with auto-resume off', async () => {
    boxService.findOne.mockResolvedValue({
      ...box,
      state: BoxState.STARTED,
      desiredState: 'started',
      autoResume: false,
    })

    await expect(controller.ensureReady('box-1')).resolves.toBeUndefined()
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
  })

  it.each(['stopped', 'destroyed'])(
    'refuses a box with auto-resume off whose desired state is %s, not a paused one',
    async (desiredState) => {
      boxService.findOne.mockResolvedValue({ ...box, state: BoxState.STARTED, desiredState, autoResume: false })

      await expect(controller.ensureReady('box-1')).rejects.toBeInstanceOf(ConflictException)
    },
  )

  it('still hands an auto-resume box caught mid-stop to auto-resume, which restarts it', async () => {
    boxService.findOne.mockResolvedValue({ ...box, state: BoxState.STARTED, desiredState: 'stopped' })

    await controller.ensureReady('box-1')

    expect(autoResume.ensureReady).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'box-1' }),
      organization,
      undefined,
      {
        requestedAt: expect.any(Date),
        monotonicStart: expect.any(Number),
      },
      false,
      'ensure_ready',
    )
  })

  it.each([
    [BoxState.ARCHIVED, null, 400, 'invalid_state'],
    [BoxState.ARCHIVED, 'engine_unavailable', 400, 'engine_unavailable'],
    [BoxState.ERROR, 'engine_unavailable', 400, 'engine_unavailable'],
    [BoxState.ARCHIVING, null, 400, 'invalid_state'],
    [BoxState.RESIZING, null, 400, 'invalid_state'],
  ])('refuses %s with cause %s before starting the Box', async (state, failureCode, status, code) => {
    boxService.findOne.mockResolvedValue({ ...box, state, failureCode })
    await expect(controller.ensureReady(box.id)).rejects.toMatchObject({ status, response: { code, boxId: box.id } })
    expect(calls).toEqual([])
  })

  it('treats a missing organization on an existing Box as an internal error', async () => {
    organizationService.findOne.mockResolvedValue(null)

    await expect(controller.ensureReady(box.id)).rejects.toMatchObject({ status: 404, response: { code: 'internal' } })
    expect(autoResume.ensureReady).not.toHaveBeenCalled()
  })

  it('forwards an ERROR box matching Runner VM readiness timeout to autoResume', async () => {
    const errorBox = {
      ...box,
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      failureCode: null,
      errorReason: 'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)',
    }
    boxService.findOne.mockResolvedValue(errorBox)

    await controller.ensureReady(box.id)

    expect(calls).toEqual(['activity', 'ensureReady'])
    expect(autoResume.ensureReady).toHaveBeenCalledWith(
      errorBox,
      organization,
      undefined,
      expect.any(Object),
      false,
      'ensure_ready',
    )
  })

  it.each([
    ['Timeout while starting box', 'engine_unavailable'],
    [STALE_JOB_ERROR_REASON, 'engine_unavailable'],
    ['unexpected crash', 'internal'],
  ])('fast-fails non-retryable ERROR (%s) before updateLastActivityAt with %s', async (errorReason, expectedCode) => {
    boxService.findOne.mockResolvedValue({
      ...box,
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      failureCode: null,
      errorReason,
    })

    await expect(controller.ensureReady(box.id)).rejects.toMatchObject({
      status: 400,
      response: { code: expectedCode, boxId: box.id },
    })
    expect(calls).toEqual([])
  })

  it('maps a BoxReadinessError thrown during retry rejection to 400 engine_unavailable', async () => {
    const errorBox = {
      ...box,
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      failureCode: null,
      errorReason: 'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)',
    }
    boxService.findOne.mockResolvedValue(errorBox)
    autoResume.ensureReady.mockRejectedValue(new BoxReadinessError(errorBox, box.id))

    await expect(controller.ensureReady(box.id)).rejects.toMatchObject({
      status: 400,
      response: { code: 'engine_unavailable', boxId: box.id },
    })
  })
})
