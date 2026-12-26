/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import 'reflect-metadata'
import { BoxVolumeAttachmentGuard } from '../box/guards/box-volume-attachment.guard'
import { BadRequestException, CallHandler, ExecutionContext, HttpException, ValidationPipe } from '@nestjs/common'
import { PIPES_METADATA } from '@nestjs/common/constants'
import { Reflector } from '@nestjs/core'
import { firstValueFrom, from, of } from 'rxjs'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { AuditInterceptor } from '../audit/interceptors/audit.interceptor'
import { BoxConflictError } from '../box/errors/box-conflict.error'
import { BoxReadinessError } from '../box/errors/box-readiness.error'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { BoxliteBoxController } from './boxlite-box.controller'
import { Context } from '../common/context/context'
import { CreateBoxDto } from './dto/create-box.dto'
import { Box } from '../box/entities/box.entity'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxService } from '../box/services/box.service'
import { Organization } from '../organization/entities/organization.entity'

describe('api_conformance running Box removal', () => {
  it.each(['omitted', 'false', 'true'])('checks deletion with force=%s', async (force) => {
    const box = Object.assign(new Box('region-1', 'running-box'), {
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.STARTED,
      pending: false,
    })
    const requestDestroy = jest.fn().mockResolvedValue(box)
    // Run the controller and service through the last boundary before a database write.
    const service = Object.assign(Object.create(BoxService.prototype), {
      findOneByIdOrName: jest.fn().mockResolvedValue(box),
      findOne: jest.fn().mockResolvedValue(box),
      boxRepository: {
        findWithCheckpointState: jest.fn().mockResolvedValue({ box }),
        requestDestroy,
      },
      eventEmitter: { emit: jest.fn() },
    })
    const controller = new BoxliteBoxController(service, {} as any, {} as any, {} as any, {} as any)
    const request = { query: force === 'omitted' ? {} : { force } }
    const key = `remove.cloud-${force}`
    try {
      await controller.removeBox({ organizationId: box.organizationId } as any, box.id, {} as Context, request as any)
    } catch (error) {
      if (force === 'true' || !(error instanceof HttpException) || error.getStatus() !== 409) throw error
      expect(requestDestroy).not.toHaveBeenCalled()
      process.stdout.write(`CONFORMANCE ${key} pass\n`)
      return
    }
    expect(service.findOne).toHaveBeenCalledWith(box.id, true)
    expect(requestDestroy).toHaveBeenCalledTimes(1)
    expect(requestDestroy).toHaveBeenCalledWith(box)
    process.stdout.write(`CONFORMANCE ${key} ${force === 'true' ? 'pass' : 'destroyed'}\n`)
  })
})

describe('BoxliteBoxController existing box lookup', () => {
  it.each([false, true])('reads the existing box for current policy=%s', async (enabled) => {
    const box = new Box('region-1', 'saved-box')
    const organization = new Organization()
    organization.nestedVirtualizationEnabled = enabled
    const boxService = {
      findOneByIdOrName: jest.fn().mockResolvedValue(box),
      toBoxDtoWithExitCode: jest.fn().mockResolvedValue({ id: box.id, name: box.name, state: 'started' }),
    }
    const controller = new BoxliteBoxController(boxService as any, {} as any, {} as any, {} as any, {} as any)
    const response = await controller.getBox({ organizationId: organization.id, organization } as any, box.name)
    expect(response.box_id).toBe(box.id)
    expect(response).not.toHaveProperty('reuse_error')
    expect(box).not.toHaveProperty('nestedVirtualization')
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith(box.name, organization.id)
    expect(boxService.toBoxDtoWithExitCode).toHaveBeenCalledWith(box)
  })
})

// `openapi/box.openapi.yaml` declares `additionalProperties: false` on
// CreateBoxRequest, and both other servers enforce it — `boxlite serve` via
// `#[serde(deny_unknown_fields)]`, the reference server via
// `extra="forbid"`. This controller has to agree, or a caller can hand it a
// sandbox knob and get a 201 plus a box that ignored it.
//
// The pipe is read off the controller class rather than reconstructed here:
// a locally-built pipe would pass even if the @UsePipes decorator were
// deleted, which is the failure this is meant to catch.
describe('BoxliteBoxController request validation', () => {
  const pipes: unknown[] = Reflect.getMetadata(PIPES_METADATA, BoxliteBoxController) ?? []
  const pipe = pipes.find((candidate): candidate is ValidationPipe => candidate instanceof ValidationPipe)
  const meta = { type: 'body' as const, metatype: CreateBoxDto }

  it('installs a ValidationPipe on the controller', () => {
    expect(pipe).toBeDefined()
  })

  it.each([
    ['a security preset', { security: 'development' }],
    ['a sandbox security object', { advanced: { security: { jailer_enabled: false } } }],
    ['privileged mode', { privileged: true }],
    ['an unrecognised field', { totally_made_up: 1 }],
  ])('rejects %s', async (_label, extra) => {
    await expect(pipe!.transform({ image: 'alpine:latest', ...extra }, meta)).rejects.toThrow(BadRequestException)
  })

  // Fields the spec declares and the other two servers implement, but this one
  // does not. Whitelisting alone would report them as "property X should not
  // exist"; each carries a message saying why and what to do instead. The
  // assertion is on the message, so deleting a constraint and falling back to
  // the generic whitelist error is a failure, not a silent pass.
  it.each([
    ['rootfs_path', { rootfs_path: '/srv/rootfs' }, 'local-only'],
    ['advanced', { advanced: { capabilities: { add: ['SYS_ADMIN'] } } }, 'not supported for cloud'],
    ['tty', { tty: true }, 'not supported for cloud'],
    ['ports', { ports: [{ guest_port: 3000 }] }, 'local-only'],
  ])('rejects %s with an actionable message', async (_label, extra, fragment) => {
    // BadRequestException.message is the generic "Bad Request Exception";
    // class-validator's per-field messages live in the response body.
    const error = await pipe!.transform({ image: 'alpine:latest', ...extra }, meta).then(
      () => null,
      (e: BadRequestException) => e,
    )

    expect(error).toBeInstanceOf(BadRequestException)
    const body = error!.getResponse() as { message: string[] }
    expect(body.message.join(' | ')).toContain(fragment)
  })

  // Only asking for a terminal is refused. `false` is the schema default
  // (openapi/box.openapi.yaml), so a client may send it explicitly even though
  // no in-repo one does — rest/types.rs sends tty via then_some(true), which
  // omits the key entirely when it is false.
  it('accepts tty: false as a no-op', async () => {
    const dto: CreateBoxDto = await pipe!.transform({ image: 'alpine:latest', tty: false }, meta)

    expect(dto.tty).toBe(false)
  })

  it('preserves guest privileged and rejects non-booleans', async () => {
    await expect(pipe!.transform({ image: 'alpine:latest', advanced: null }, meta)).rejects.toThrow()
    const dto = await pipe!.transform({ image: 'docker:27.5.1-dind', advanced: { privileged: true } }, meta)
    expect(dto.advanced.privileged).toBe(true)
    await expect(
      pipe!.transform({ image: 'docker:27.5.1-dind', advanced: { privileged: 'true' } }, meta),
    ).rejects.toThrow()
    await expect(
      pipe!.transform({ image: 'docker:27.5.1-dind', advanced: { privileged: null } }, meta),
    ).rejects.toThrow()
  })

  it('rejects an unrecognised field nested inside network', async () => {
    await expect(
      pipe!.transform({ image: 'alpine:latest', network: { outbound: { mode: 'enabled' }, bogus: 1 } }, meta),
    ).rejects.toThrow()
  })

  // The guard above is worthless if it also rejects the bodies the API is
  // supposed to serve, so pin the supported surface against the same pipe.
  it('accepts a fully-populated supported body', async () => {
    const dto: CreateBoxDto = await pipe!.transform(
      {
        name: 'dev-box',
        image: 'python:3.11-slim',
        cpus: 2,
        memory_mib: 512,
        disk_size_gb: 10,
        working_dir: '/app',
        env: { DEBUG: '1' },
        entrypoint: ['python'],
        cmd: ['-c', 'print(1)'],
        user: '1000:1000',
        // What the Rust core actually sends when the caller did not pass -d.
        detach: false,
        auto_stop: 900,
        auto_delete: 0,
        auto_resume: true,
        network: { outbound: { mode: 'enabled', allow_net: ['api.openai.com'] }, inbound: { mode: 'disabled' } },
        volumes: [{ managed_volume: 'vol_01K2EXAMPLE', guest_path: '/data' }],
      },
      meta,
    )

    expect(dto.image).toBe('python:3.11-slim')
    expect(dto.network?.outbound?.allow_net).toEqual(['api.openai.com'])
    expect(dto.volumes?.[0]?.guest_path).toBe('/data')
  })

  // Already-deployed callers send the pre-split flat network shape. Whitelisting
  // must not turn that into a 400 — `normalizeNetworkShape` rewrites it to the
  // nested form before validation sees it.
  it('still accepts the deprecated flat network shape', async () => {
    const dto: CreateBoxDto = await pipe!.transform(
      { image: 'alpine:latest', network: { mode: 'enabled', allow_net: ['api.openai.com'] } },
      meta,
    )

    expect(dto.network?.outbound?.mode).toBe('enabled')
  })

  // #1350 dropped the `volume://` scheme and the `host_path` alias for a typed
  // `managed_volume` the server resolves as either an id or a name. Both forms
  // must survive the whitelist.
  it.each([
    ['an id', 'vol_01K2EXAMPLE'],
    ['a name', 'my-volume'],
  ])('accepts a managed volume addressed by %s', async (_label, selector) => {
    const dto: CreateBoxDto = await pipe!.transform(
      { image: 'alpine:latest', volumes: [{ managed_volume: selector, guest_path: '/data' }] },
      meta,
    )

    expect(dto.volumes?.[0]?.managed_volume).toBe(selector)
  })
})

// Enabling inbound access exposes its services to anyone, so this route must ask
// for the same permission as the dashboard's toggle. Read off the real
// handler, as the pipe above is, so deleting the decorator fails here.
describe('BoxliteBoxController permissions', () => {
  it('requires WRITE_BOXES to change inbound access', () => {
    const required = new Reflector().get(
      RequiredOrganizationResourcePermissions,
      BoxliteBoxController.prototype.updateInboundNetwork,
    )

    expect(required).toEqual([OrganizationResourcePermission.WRITE_BOXES])
  })
})

describe('BoxliteBoxController volume mount options', () => {
  const { READ_VOLUMES, WRITE_VOLUMES, WRITE_BOXES } = OrganizationResourcePermission

  function makeController() {
    const boxService = {
      create: jest.fn().mockResolvedValue({ id: 'box-1', state: 'started' }),
      toBoxDto: jest.fn(),
    }
    const boxStateWaiter = { waitForStarted: jest.fn() }
    const commerceBoxLimitService = { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(10) }
    const controller = new BoxliteBoxController(
      boxService as any,
      boxStateWaiter as any,
      commerceBoxLimitService as any,
      {} as any,
      {} as any,
    )
    return { controller, boxService }
  }

  function keyContext(permissions: OrganizationResourcePermission[]) {
    return {
      role: 'user',
      organization: { id: 'org-1' },
      organizationId: 'org-1',
      // Owner on purpose: a key is bounded by its own permissions, not widened
      // by whoever owns it.
      organizationUser: { role: 'owner', assignedRoles: [] },
      apiKey: { permissions },
    } as any
  }

  it('accepts read-only and typed mounts', async () => {
    const { controller, boxService } = makeController()
    const dto = {
      image: 'alpine:latest',
      mounts: [{ type: 'volume', source: 'vol_1', target: '/data', read_only: true }],
    } as any

    await controller.createBox(keyContext([WRITE_BOXES, READ_VOLUMES, WRITE_VOLUMES]), dto, Context.user())
    expect(boxService.create).toHaveBeenCalledTimes(1)
  })
})

// GHSA-2qqv-7cwv-mj8h / POL-845: attaching a managed volume is authorized on
// the caller's volume permissions, independently of WRITE_BOXES. A box-capable
// key must not reach a volume through box creation.
describe('Box volume attachment permission guard', () => {
  const { READ_VOLUMES, WRITE_VOLUMES, WRITE_BOXES } = OrganizationResourcePermission
  const volumeRequests = [
    { volumes: [{ managed_volume: 'volume', guest_path: '/data' }] },
    { mounts: [{ type: 'volume', source: 'volume', target: '/data' }] },
  ]
  const owner = { role: 'user', organizationUser: { role: 'owner' } }
  const key = (permissions: OrganizationResourcePermission[]) => ({ ...owner, apiKey: { permissions } })
  const member = (permissions?: OrganizationResourcePermission[]) => ({
    role: 'user',
    organizationUser: { role: 'member', assignedRoles: permissions && [{ permissions }] },
  })
  function check(user: unknown, body?: { volumes?: unknown[]; mounts?: unknown[] }) {
    const request = { user, body }
    return new BoxVolumeAttachmentGuard().canActivate({
      switchToHttp: () => ({ getRequest: () => request }),
    } as ExecutionContext)
  }

  it.each([
    ['Box-only key', key([WRITE_BOXES])],
    ['read-only volume key', key([WRITE_BOXES, READ_VOLUMES])],
    ['write-only volume key', key([WRITE_BOXES, WRITE_VOLUMES])],
    ['member without volume permissions', member([WRITE_BOXES])],
    ['member without assigned roles', member()],
  ])('refuses attachment for a %s', (_role, user) => {
    for (const body of volumeRequests) {
      expect(() => check(user, body)).toThrow('Attaching a volume requires: read:volumes, write:volumes')
    }
  })

  it.each([
    ['key with both volume permissions', key([READ_VOLUMES, WRITE_VOLUMES])],
    ['member with both volume permissions', member([READ_VOLUMES, WRITE_VOLUMES])],
    ['interactive owner', owner],
    ['system admin', { role: 'admin' }],
  ])('allows attachment for a %s', (_role, user) => {
    for (const body of volumeRequests) expect(check(user, body)).toBe(true)
  })

  it('allows a Box-only key to create without a volume', () => {
    expect(check(key([WRITE_BOXES]))).toBe(true)
  })
})

describe('BoxliteBoxController creation diagnostics', () => {
  it('logs non-sensitive context when an admitted Box fails while starting', async () => {
    const failure = new BoxReadinessError(
      { errorReason: 'runner has not declared filestore', failureCode: 'engine_unavailable' },
      'box-1',
    )
    const boxService = {
      create: jest.fn().mockResolvedValue({ id: 'box-1', state: 'creating' }),
    }
    const boxStateWaiter = { waitForStarted: jest.fn().mockRejectedValue(failure) }
    const controller = new BoxliteBoxController(
      boxService as any,
      boxStateWaiter as any,
      { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(10) } as any,
      {} as any,
      {} as any,
    )
    const log = jest.spyOn((controller as any).logger, 'error').mockImplementation(() => undefined)
    const auth = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any
    const dto = { image: 'alpine:latest', volumes: [{ managed_volume: 'vol-1', guest_path: '/data' }] } as any

    await expect(controller.createBox(auth, dto, Context.user())).rejects.toBe(failure)
    expect(log).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.create.failed',
        boxId: 'box-1',
        organizationId: 'org-1',
        statusCode: 503,
        code: 'engine_unavailable',
        volumeCount: 1,
        volumeIds: ['vol-1'],
        mountPaths: ['/data'],
        errorName: 'BoxReadinessError',
      }),
      'Box creation failed',
    )
    expect(log.mock.calls[0][0]).not.toHaveProperty('image')
    expect(log.mock.calls[0][0]).not.toHaveProperty('env')
    expect(log.mock.calls[0][0]).not.toHaveProperty('err')
  })

  it('does not serialize database queries or parameters when Box insertion fails', async () => {
    const secret = 'do-not-log-box-auth-token'
    const failure = Object.assign(new Error('duplicate key value'), {
      name: 'QueryFailedError',
      query: 'INSERT INTO box (env, authToken) VALUES ($1, $2)',
      parameters: ['secret-environment-value', secret],
      driverError: { code: '23505', detail: secret },
    })
    const controller = new BoxliteBoxController(
      { create: jest.fn().mockRejectedValue(failure) } as any,
      {} as any,
      { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(10) } as any,
      {} as any,
      {} as any,
    )
    const log = jest.spyOn((controller as any).logger, 'error').mockImplementation(() => undefined)
    const auth = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any

    await expect(controller.createBox(auth, { image: 'alpine:latest' } as any, Context.user())).rejects.toBe(failure)

    expect(JSON.stringify(log.mock.calls)).not.toContain(secret)
    expect(JSON.stringify(log.mock.calls)).not.toContain('secret-environment-value')
    expect(log).toHaveBeenCalledWith(
      expect.objectContaining({
        event: 'box.create.failed',
        errorName: 'QueryFailedError',
        databaseErrorCode: '23505',
      }),
      'Box creation failed',
    )
    expect(log.mock.calls[0][0]).not.toHaveProperty('err')
  })

  // Pin the C1 anchor: the create snapshot must be marked freshFromInsert so
  // the waiter skips its post-subscribe cached re-read. Dropping the flag
  // would silently restore a guaranteed cache-miss read on every create.
  it('hands the create snapshot to the waiter as a freshFromInsert box', async () => {
    const boxService = {
      create: jest.fn().mockResolvedValue({ id: 'box-1', state: 'creating' }),
    }
    const boxStateWaiter = { waitForStarted: jest.fn().mockRejectedValue(new Error('stop')) }
    const controller = new BoxliteBoxController(
      boxService as any,
      boxStateWaiter as any,
      { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(10) } as any,
      {} as any,
      {} as any,
    )
    const auth = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any

    await expect(controller.createBox(auth, { image: 'alpine:latest' } as any, Context.user())).rejects.toBeDefined()

    expect(boxStateWaiter.waitForStarted).toHaveBeenCalledTimes(1)
    const initialBox = boxStateWaiter.waitForStarted.mock.calls[0][4]
    expect(initialBox).toMatchObject({ id: 'box-1', freshFromInsert: true })
  })

  // The checkpoint flow is the opposite of create on purpose: createBox
  // notifies the runner before the wait begins, so a fast import failure can
  // publish ERROR before the waiter registers its callback and pub/sub drops
  // it. The snapshot must stay unmarked so the post-subscribe re-read — not
  // the 2s backstop — surfaces that failure.
  it('hands the checkpoint snapshot to the waiter unmarked so the re-read runs', async () => {
    const boxStateWaiter = { waitForStarted: jest.fn().mockRejectedValue(new Error('stop')) }
    const checkpointRecoverService = {
      createBox: jest.fn().mockResolvedValue({ id: 'box-9', state: BoxState.RESTORING }),
    }
    const controller = new BoxliteBoxController(
      {} as any,
      boxStateWaiter as any,
      { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(10) } as any,
      checkpointRecoverService as any,
      {} as any,
    )
    const auth = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any

    await expect(controller.createBox(auth, { checkpoint_id: 'cp-1' } as any, Context.user())).rejects.toBeDefined()

    expect(boxStateWaiter.waitForStarted).toHaveBeenCalledTimes(1)
    const initialBox = boxStateWaiter.waitForStarted.mock.calls[0][4]
    expect(initialBox).toMatchObject({ id: 'box-9', state: BoxState.RESTORING })
    expect(initialBox).not.toHaveProperty('freshFromInsert')
  })
})

// Both settled outcomes can be artifacts of the deferred-admission race: the
// abort of a startup failure, and the admitted guard's 409. When they pair up
// — whichever settles first — the answer must come from the row's persisted
// verdict, not from the race's own 409.
describe('BoxliteBoxController deferred admission race', () => {
  afterEach(() => jest.restoreAllMocks())

  function makeDeferredHarness({
    finalize,
    waitForStarted,
    persistedRow,
  }: {
    finalize: () => Promise<never>
    waitForStarted: () => Promise<unknown>
    persistedRow?: { state: BoxState; errorReason?: string }
  }) {
    const speculativeWork = {
      maxCreatedBoxes: Promise.resolve(10),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn().mockResolvedValue(speculativeWork),
      finalize: jest.fn(finalize),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const boxService = {
      create: jest.fn().mockResolvedValue({ id: 'box-1', state: BoxState.STARTING, cpu: 1, memory: 1, disk: 1 }),
      findCreatingBox: jest.fn().mockResolvedValue(persistedRow),
    }
    const boxStateWaiter = { waitForStarted: jest.fn(waitForStarted) }
    const controller = new BoxliteBoxController(
      boxService as any,
      boxStateWaiter as any,
      {} as any,
      {} as any,
      {} as any,
      speculativeAdmission as any,
    )
    jest.spyOn((controller as any).logger, 'error').mockImplementation(() => undefined)
    const auth = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any
    return {
      boxService,
      create: () => controller.createBox(auth, { image: 'alpine:latest' } as any, Context.user()),
    }
  }

  // The admission rejects on a macrotask, so the abort artifact of the startup
  // failure always wins the race; the admitted guard's 409 lands second.
  const deferredConflict = (conflict: BoxConflictError) => (): Promise<never> =>
    new Promise<never>((_, reject) => setTimeout(() => reject(conflict), 0))
  const abortFailure = () => {
    const abort = new Error('Box create aborted')
    abort.name = 'AbortError'
    return Promise.reject(abort)
  }

  it('reports the persisted failure when an abort artifact lands before the admitted guard 409', async () => {
    const { create, boxService } = makeDeferredHarness({
      finalize: deferredConflict(new BoxConflictError()),
      waitForStarted: abortFailure,
      persistedRow: { state: BoxState.ERROR, errorReason: 'runner exploded during pull' },
    })

    const error = (await create().catch((failure: unknown) => failure)) as HttpException

    expect(error).toBeInstanceOf(BoxReadinessError)
    expect(error).not.toBeInstanceOf(BoxConflictError)
    expect(error.getResponse()).toMatchObject({
      message: 'Box state transition failed: runner exploded during pull',
      code: 'internal',
      boxId: 'box-1',
    })
    // The artifact pair pays its one error-path read, cache-off.
    expect(boxService.findCreatingBox).toHaveBeenCalledWith('box-1', 'org-1')
  })

  it('reports the persisted failure when the admitted guard 409 lands beside a committed startup', async () => {
    const { create, boxService } = makeDeferredHarness({
      finalize: deferredConflict(new BoxConflictError()),
      waitForStarted: () => Promise.resolve({ id: 'box-1', state: BoxState.STARTED }),
      persistedRow: { state: BoxState.ERROR, errorReason: 'runner exploded after commit' },
    })

    const error = (await create().catch((failure: unknown) => failure)) as HttpException

    expect(error).toBeInstanceOf(BoxReadinessError)
    expect(error).not.toBeInstanceOf(BoxConflictError)
    expect(error.getResponse()).toMatchObject({
      message: 'Box state transition failed: runner exploded after commit',
      code: 'internal',
      boxId: 'box-1',
    })
    expect(boxService.findCreatingBox).toHaveBeenCalledWith('box-1', 'org-1')
  })

  // The abort artifact reads the row once for the persisted verdict; when the
  // row carries none but the admission settled the admitted guard's 409, the
  // 409 itself is the honest fallback — the AbortError would surface as a 500.
  it('keeps the admitted guard 409 as the fallback when the row carries no verdict', async () => {
    const { create, boxService } = makeDeferredHarness({
      finalize: deferredConflict(new BoxConflictError()),
      waitForStarted: abortFailure,
      persistedRow: { state: BoxState.STARTING },
    })

    const error = (await create().catch((failure: unknown) => failure)) as HttpException

    expect(error).toBeInstanceOf(BoxConflictError)
    expect(error).not.toBeInstanceOf(BoxReadinessError)
    // The one error-path read answered with a live row, so the admission's
    // own artifact is what the caller sees.
    expect(boxService.findCreatingBox).toHaveBeenCalledWith('box-1', 'org-1')
  })

  // The diagnostic read shares the wait lane this request already found
  // hanging; a read that never settles must not hold the response past the
  // failure it explains — the deadline settles the fallback instead.
  it('settles on the fallback when the persisted-failure read never answers', async () => {
    jest.useFakeTimers()
    try {
      const abort = new Error('Box create aborted')
      abort.name = 'AbortError'
      const { create, boxService } = makeDeferredHarness({
        finalize: () => Promise.reject(abort),
        waitForStarted: () => new Promise(() => undefined),
        persistedRow: { state: BoxState.STARTING },
      })
      boxService.findCreatingBox.mockImplementation(() => new Promise(() => undefined))

      const pending = create().catch((failure: unknown) => failure)
      await jest.advanceTimersByTimeAsync(0) // the admission settles; the race reports its artifact
      await jest.advanceTimersByTimeAsync(2_000) // the diagnostic read's deadline passes

      const error = (await pending) as Error
      // The fallback is the admission artifact that won the race, not a hang
      // and not a substituted error.
      expect(error.name).toBe('AbortError')
      expect(boxService.findCreatingBox).toHaveBeenCalledWith('box-1', 'org-1')
    } finally {
      jest.useRealTimers()
    }
  })
})

// The audit log for a visibility change must name the box and the mode asked
// for, and nothing else from the body. Driven through the real interceptor
// with the handler's own @Audit metadata, so a wrong extractor fails here.
describe('BoxliteBoxController inbound audit', () => {
  it('records the box and the requested mode', async () => {
    const auditService = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      updateLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
    }
    const interceptor = new AuditInterceptor(new Reflector(), auditService as any)
    const request = {
      url: '/api/v1/boxes/box-1/network/inbound',
      ip: '127.0.0.1',
      params: { boxId: 'box-1' },
      body: { mode: 'enabled', allow_net: [] },
      user: { userId: 'user-1', email: 'dev@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const context = {
      getHandler: () => BoxliteBoxController.prototype.updateInboundNetwork,
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => ({ statusCode: 200 }) }),
    } as unknown as ExecutionContext
    const next: CallHandler = { handle: () => of({ mode: 'enabled' }) }

    await firstValueFrom(interceptor.intercept(context, next))

    expect(auditService.createLog).toHaveBeenCalledWith(
      expect.objectContaining({
        action: AuditAction.UPDATE_INBOUND_ACCESS,
        targetType: AuditTarget.BOX,
        targetId: 'box-1',
        metadata: { body: { mode: 'enabled' } },
      }),
      expect.any(Number),
    )
  })
})

describe('BoxliteBoxController lifecycle audit target', () => {
  const box = Object.assign(new Box('region-1', 'my-box'), { id: 'box-id-1' })

  async function audit(handler: 'removeBox' | 'stopBox', stopError?: Error) {
    const auditService = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      updateLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
    }
    const boxService = {
      findOneByIdOrName: jest.fn().mockResolvedValue(box),
      destroy: jest.fn().mockResolvedValue(box),
      stop: stopError ? jest.fn().mockRejectedValue(stopError) : jest.fn().mockResolvedValue(box),
      toBoxDto: jest.fn().mockResolvedValue({ id: box.id, name: box.name, state: 'stopped' }),
    }
    const controller = new BoxliteBoxController(boxService as any, {} as any, {} as any, {} as any, {} as any)
    const interceptor = new AuditInterceptor(new Reflector(), auditService as any)
    const request = {
      url: `/api/v1/boxes/${box.name}`,
      ip: '127.0.0.1',
      params: { boxId: box.name },
      user: { userId: 'user-1', email: 'dev@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const context = {
      getHandler: () => BoxliteBoxController.prototype[handler],
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => ({ statusCode: 200 }) }),
    } as unknown as ExecutionContext
    const next: CallHandler = {
      handle: () =>
        from(controller[handler]({ organizationId: 'org-1' } as any, box.name, {} as Context, request as any)),
    }

    await firstValueFrom(interceptor.intercept(context, next), { defaultValue: undefined }).catch(() => undefined)
    return Object.assign(auditService.updateLog, { boxService })
  }

  it('acts on the resolved Box by ID only, never falling back to a name', async () => {
    const { boxService } = await audit('removeBox')
    expect(boxService.destroy).toHaveBeenCalledWith(box.id, 'org-1', expect.anything(), 'id')
    const stopped = await audit('stopBox')
    expect(stopped.boxService.stop).toHaveBeenCalledWith(box.id, 'org-1', expect.anything(), undefined, 'id')
  })

  it('records the Box ID when a Box is deleted by name', async () => {
    expect(await audit('removeBox')).toHaveBeenCalledWith(
      'audit-1',
      expect.objectContaining({ targetId: box.id }),
      expect.any(Number),
    )
  })

  it('records the Box ID when stopping a Box by name fails', async () => {
    expect(await audit('stopBox', new BadRequestException('Box is not started'))).toHaveBeenCalledWith(
      'audit-1',
      expect.objectContaining({ targetId: box.id, statusCode: 400 }),
      expect.any(Number),
    )
  })
})
