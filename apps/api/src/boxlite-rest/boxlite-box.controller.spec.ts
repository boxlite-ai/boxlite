/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import 'reflect-metadata'
import { BoxVolumeAttachmentGuard } from '../box/guards/box-volume-attachment.guard'
import { BadRequestException, CallHandler, ExecutionContext, ValidationPipe } from '@nestjs/common'
import { PIPES_METADATA } from '@nestjs/common/constants'
import { Reflector } from '@nestjs/core'
import { ConfigService } from '@nestjs/config'
import { firstValueFrom, of } from 'rxjs'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { AuditInterceptor } from '../audit/interceptors/audit.interceptor'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { BoxliteBoxController } from './boxlite-box.controller'
import { Context } from '../common/context/context'
import { CreateBoxDto } from './dto/create-box.dto'
import { Box } from '../box/entities/box.entity'
import { Organization } from '../organization/entities/organization.entity'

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
    ['the simulation-only switch on real creation', { emtpy_exec: true }],
  ])('rejects %s', async (_label, extra) => {
    await expect(pipe!.transform({ image: 'alpine:latest', ...extra }, meta)).rejects.toThrow()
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
  it('accepts a boolean emtpy_exec only on the simulation route', async () => {
    const parameterTypes = Reflect.getMetadata('design:paramtypes', BoxliteBoxController.prototype, 'createSimulate')
    const simulationMeta = { type: 'body' as const, metatype: parameterTypes[1] }
    const dto = await pipe!.transform({ image: 'base', emtpy_exec: true }, simulationMeta)

    expect(dto.emtpy_exec).toBe(true)
    await expect(pipe!.transform({ image: 'base', emtpy_exec: 'true' }, simulationMeta)).rejects.toThrow()
  })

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

  function makeController(config?: ConfigService) {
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
      config,
    )
    return { controller, boxService, commerceBoxLimitService }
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

  it('rejects read-only managed volumes until the rollout flag is enabled', async () => {
    const { controller, boxService } = makeController()
    const dto = {
      image: 'alpine:latest',
      volumes: [{ managed_volume: 'vol_1', guest_path: '/data', read_only: true }],
    } as any

    await expect(
      controller.createBox(keyContext([WRITE_BOXES, READ_VOLUMES, WRITE_VOLUMES]), dto, Context.user()),
    ).rejects.toThrow('VOLUME_READ_ONLY_DISABLED')
    expect(boxService.create).not.toHaveBeenCalled()
  })

  it('rejects typed mounts until the rollout flag is enabled', async () => {
    const { controller, boxService } = makeController()
    const dto = {
      image: 'alpine:latest',
      mounts: [{ type: 'volume', source: 'vol_1', target: '/data' }],
    } as any

    await expect(
      controller.createBox(keyContext([WRITE_BOXES, READ_VOLUMES, WRITE_VOLUMES]), dto, Context.user()),
    ).rejects.toThrow('VOLUME_MOUNT_OPTIONS_DISABLED')
    expect(boxService.create).not.toHaveBeenCalled()
  })

  it('accepts mount options after both rollout flags are enabled', async () => {
    const config = new ConfigService({ volume: { readOnlyEnabled: true, typedMountsEnabled: true } })
    const { controller, boxService } = makeController(config)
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

// GHSA-2qqv-7cwv-mj8h / POL-845: attaching a managed volume is authorized on
// the caller's volume permissions, independently of WRITE_BOXES. A box-capable
// key must not reach a volume through box creation.
describe('BoxliteBoxController volume attachment authorization', () => {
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
    return { controller, boxService, commerceBoxLimitService }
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

  // A non-owner member with no API key is caught by neither bypass, so it is
  // bounded by the permissions its assigned roles carry, resolved exactly as the
  // guard resolves them (assignedRoles.flatMap, a missing list treated as none).
  function memberContext(assignedRoles: Array<{ permissions: OrganizationResourcePermission[] }> | undefined) {
    return {
      role: 'user',
      organization: { id: 'org-1' },
      organizationId: 'org-1',
      organizationUser: { role: 'member', assignedRoles },
    } as any
  }

  const dtoWithVolume = { image: 'alpine:latest', volumes: [{ managed_volume: 'vol_1', guest_path: '/data' }] } as any

  it('refuses a key missing only read:volumes', async () => {
    const { controller, boxService } = makeController()

    await expect(
      controller.createBox(keyContext([WRITE_BOXES, WRITE_VOLUMES]), dtoWithVolume, Context.user()),
    ).rejects.toThrow(/read:volumes/)
    expect(boxService.create).not.toHaveBeenCalled()
  })

  it('starts box creation reads before the Commerce limit request finishes', async () => {
    const { controller, boxService, commerceBoxLimitService } = makeController()
    let resolveLimit!: (value: number) => void
    commerceBoxLimitService.resolveMaxCreatedBoxes.mockReturnValue(
      new Promise<number>((resolve) => {
        resolveLimit = resolve
      }),
    )

    const creating = controller.createBox(keyContext([WRITE_BOXES]), { image: 'alpine:latest' } as any, Context.user())
    await new Promise(setImmediate)
    const createStarted = boxService.create.mock.calls.length === 1
    resolveLimit(10)
    await creating

    expect(createStarted).toBe(true)
    await expect(boxService.create.mock.calls[0][3].maxCreatedBoxesPromise).resolves.toBe(10)
  })

  it('allows a key holding both volume permissions', async () => {
    const { controller, boxService } = makeController()

    await controller.createBox(keyContext([WRITE_BOXES, READ_VOLUMES, WRITE_VOLUMES]), dtoWithVolume, Context.user())

    expect(boxService.create).toHaveBeenCalledTimes(1)
  })

  it('does not gate a volume-free create on volume permissions', async () => {
    const { controller, boxService } = makeController()

    await controller.createBox(keyContext([WRITE_BOXES]), { image: 'alpine:latest' } as any, Context.user())

    expect(boxService.create).toHaveBeenCalledTimes(1)
  })

  it('exempts a system admin and an interactive owner without a key', async () => {
    const { controller, boxService } = makeController()
    const admin = { role: 'admin', organization: { id: 'org-1' }, organizationId: 'org-1' } as any
    const owner = {
      role: 'user',
      organization: { id: 'org-1' },
      organizationId: 'org-1',
      organizationUser: { role: 'owner', assignedRoles: [] },
    } as any

    await controller.createBox(admin, dtoWithVolume, Context.user())
    await controller.createBox(owner, dtoWithVolume, Context.user())

    expect(boxService.create).toHaveBeenCalledTimes(2)
  })

  it('allows a member whose assigned roles grant both volume permissions', async () => {
    const { controller, boxService } = makeController()

    await controller.createBox(
      memberContext([{ permissions: [READ_VOLUMES, WRITE_VOLUMES] }]),
      dtoWithVolume,
      Context.user(),
    )

    expect(boxService.create).toHaveBeenCalledTimes(1)
  })

  it('refuses a member whose assigned roles lack the volume permissions', async () => {
    const { controller, boxService } = makeController()

    await expect(
      controller.createBox(memberContext([{ permissions: [WRITE_BOXES] }]), dtoWithVolume, Context.user()),
    ).rejects.toThrow(/Attaching a volume requires/)
    expect(boxService.create).not.toHaveBeenCalled()
  })

  it('refuses a member that carries no assigned roles', async () => {
    const { controller, boxService } = makeController()

    await expect(controller.createBox(memberContext(undefined), dtoWithVolume, Context.user())).rejects.toThrow(
      /Attaching a volume requires/,
    )
    expect(boxService.create).not.toHaveBeenCalled()
  })
})

describe('BoxliteBoxController creation diagnostics', () => {
  it('logs non-sensitive context when an admitted Box fails while starting', async () => {
    const failure = new BadRequestException({
      message: 'runner has not declared filestore',
      code: 'BOX_STATE_TRANSITION_FAILED',
      boxId: 'box-1',
    })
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
        statusCode: 400,
        code: 'BOX_STATE_TRANSITION_FAILED',
        volumeCount: 1,
        volumeIds: ['vol-1'],
        mountPaths: ['/data'],
        errorName: 'BadRequestException',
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
})

// The audit log for a visibility change must name the box and the mode asked
// for, and nothing else from the body. Driven through the real interceptor
// with the handler's own @Audit metadata, so a wrong extractor fails here.
describe('BoxliteBoxController inbound audit', () => {
  it('records the box and the requested mode', async () => {
    const auditService = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      createLogAsync: jest.fn().mockResolvedValue(undefined),
      leasePendingLog: jest.fn(() => ({
        ready: Promise.resolve(),
        complete: jest.fn(),
        disconnect: jest.fn(),
        renewal: Promise.resolve(),
      })),
      updateLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      updateLogAsync: jest.fn().mockResolvedValue(undefined),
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

    // The POC runs with asynchronous audit writes, so the pending row reaches
    // the writer queue as an entity built from the same extracted input.
    expect(auditService.createLogAsync).toHaveBeenCalledWith(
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
