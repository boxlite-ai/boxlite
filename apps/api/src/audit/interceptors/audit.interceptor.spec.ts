/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitter } from 'node:events'
import { CallHandler, ExecutionContext } from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { firstValueFrom, of, throwError } from 'rxjs'
import { AuditContext } from '../decorators/audit.decorator'
import { AuditAction } from '../enums/audit-action.enum'
import { AuditTarget } from '../enums/audit-target.enum'
import { AuditLog } from '../entities/audit-log.entity'
import { AuditInterceptor } from './audit.interceptor'
import { trace, SpanStatusCode } from '@opentelemetry/api'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { CustomHeaders } from '../../common/constants/header.constants'
import { AdminOrganizationNestedVirtualizationController } from '../../admin/controllers/organization-nested-virtualization.controller'

jest.mock('uuid', () => ({ v4: () => 'uuid-test' }))

const originalAsyncWrites = process.env.AUDIT_ASYNC_WRITES_ENABLED
beforeEach(() => (process.env.AUDIT_ASYNC_WRITES_ENABLED = 'false'))
afterEach(() => {
  if (originalAsyncWrites === undefined) delete process.env.AUDIT_ASYNC_WRITES_ENABLED
  else process.env.AUDIT_ASYNC_WRITES_ENABLED = originalAsyncWrites
})

describe('AuditInterceptor', () => {
  it.each([false, true])(
    'attributes the Admin allowlist audit to the target organization (failure=%s)',
    async (fails) => {
      const auditService = {
        createLog: jest.fn().mockResolvedValue({ id: 'allowlist-audit' }),
        updateLog: jest.fn().mockResolvedValue(undefined),
      }
      const interceptor = new AuditInterceptor(new Reflector(), auditService as any)
      const request = {
        url: '/admin/organizations/target-org/nested-virtualization',
        params: { organizationId: 'target-org' },
        body: { enabled: false },
        user: { userId: 'admin-user', email: 'admin@example.com', organizationId: 'admin-org' },
        get: jest.fn(),
      }
      const context = {
        getHandler: () => AdminOrganizationNestedVirtualizationController.prototype.put,
        switchToHttp: () => ({ getRequest: () => request, getResponse: () => ({ statusCode: 200 }) }),
      } as unknown as ExecutionContext
      const error = new Error('write failed')
      const result = firstValueFrom(
        interceptor.intercept(context, {
          handle: () => (fails ? throwError(() => error) : of({ enabled: false })),
        }),
      )
      if (fails) await expect(result).rejects.toBe(error)
      else await expect(result).resolves.toEqual({ enabled: false })
      expect(auditService.createLog).toHaveBeenCalledWith(
        expect.objectContaining({
          actorId: 'admin-user',
          organizationId: 'target-org',
          targetId: 'target-org',
          metadata: { body: { enabled: false } },
        }),
        expect.any(Number),
      )
      if (!fails)
        expect(auditService.updateLog).toHaveBeenCalledWith(
          'allowlist-audit',
          expect.objectContaining({ organizationId: 'target-org' }),
          5000,
        )
    },
  )

  it('runs the handler before the pending audit INSERT finishes', async () => {
    process.env.AUDIT_ASYNC_WRITES_ENABLED = 'true'
    const auditContext: AuditContext = { action: AuditAction.CREATE, targetType: AuditTarget.BOX }
    let finishInsert!: (value: { id: string }) => void
    const auditService = {
      createLog: jest.fn().mockReturnValue(new Promise((resolve) => (finishInsert = resolve))),
      updateLog: jest.fn().mockResolvedValue(undefined),
    }
    const interceptor = new AuditInterceptor({ get: () => auditContext } as any, auditService as any)
    const request = {
      url: '/boxes',
      user: { userId: 'user-1', email: 'user@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const context = {
      getHandler: jest.fn(),
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => ({ statusCode: 201 }) }),
    } as unknown as ExecutionContext
    const handle = jest.fn().mockReturnValue(of({ id: 'box-1' }))
    const next = { handle } as unknown as CallHandler

    const result = firstValueFrom(interceptor.intercept(context, next))
    await new Promise(setImmediate)
    const handlerRan = handle.mock.calls.length === 1
    finishInsert({ id: 'audit-1' })
    await expect(result).resolves.toEqual({ id: 'box-1' })

    expect(handlerRan).toBe(true)
  })

  it('captures a fast response before pending INSERT and never destroys it on lease loss', async () => {
    process.env.AUDIT_ASYNC_WRITES_ENABLED = 'true'
    const auditContext: AuditContext = {
      action: AuditAction.EXECUTE,
      targetType: AuditTarget.BOX,
      completion: 'response',
    }
    let finishInsert!: (value: { id: string }) => void
    const leaseController = new AbortController()
    const lease = {
      signal: leaseController.signal,
      ready: Promise.resolve(),
      complete: jest.fn().mockResolvedValue(undefined),
    }
    const auditService = {
      createLog: jest.fn().mockReturnValue(new Promise((resolve) => (finishInsert = resolve))),
      leasePendingLog: jest.fn().mockReturnValue(lease),
      updateLog: jest.fn(),
    }
    const interceptor = new AuditInterceptor({ get: () => auditContext } as any, auditService as any)
    const request = {
      url: '/boxes/box-1/exec',
      user: { userId: 'user-1', email: 'user@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const response = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableFinished: true,
      destroy: jest.fn(),
      destroyed: false,
    })
    const context = {
      getHandler: jest.fn(),
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => response }),
    } as unknown as ExecutionContext

    const result = firstValueFrom(interceptor.intercept(context, { handle: () => of(undefined) }))
    await new Promise(setImmediate)
    expect(response.listenerCount('finish')).toBe(1)

    response.emit('finish')
    leaseController.abort(new Error('late lease loss'))
    expect(lease.complete).toHaveBeenCalledTimes(1)
    expect(response.destroy).not.toHaveBeenCalled()

    finishInsert({ id: 'audit-1' })
    await expect(result).resolves.toBeUndefined()
    expect(auditService.createLog).toHaveBeenCalledWith(expect.any(AuditLog), expect.any(Number), true)
  })

  // The context below is synthetic on purpose: since the admin observability
  // controller was deleted, no route emits AuditAction.READ. Metadata keys are
  // resolved generically (resolveRequestMetadata iterates the extractors), so
  // `surface`/`query` cover nothing the production `body:` extractors miss —
  // what this uniquely holds is READ and a composite targetIdFromRequest.
  it('records the BoxLite source header and structured metadata for an audited request', async () => {
    const auditContext: AuditContext = {
      action: AuditAction.READ,
      targetType: AuditTarget.RUNNER,
      targetIdFromRequest: (req) => `regionId:${req.query.regionId}`,
      requestMetadata: {
        surface: () => 'admin_runners',
        query: (req) => ({ regionId: req.query.regionId }),
      },
    }
    const reflector = {
      get: jest.fn().mockReturnValue(auditContext),
    } as unknown as Reflector
    const auditService = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      updateLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
    }
    const interceptor = new AuditInterceptor(reflector, auditService as any)
    const request = {
      url: '/admin/runners?regionId=region-1',
      ip: '127.0.0.1',
      query: { regionId: 'region-1' },
      user: { userId: 'user-1', email: 'admin@example.com', organizationId: 'org-1' },
      get: jest.fn((name: string) => {
        if (name === CustomHeaders.SOURCE.name) return 'agent'
        if (name === 'user-agent') return 'boxlite-agent-test'
        return undefined
      }),
    }
    const response = { statusCode: 200 }
    const executionContext = {
      getHandler: jest.fn(),
      switchToHttp: () => ({
        getRequest: () => request,
        getResponse: () => response,
      }),
    } as unknown as ExecutionContext
    const next = {
      handle: jest.fn().mockReturnValue(of({ organizationId: 'org-1' })),
    } as unknown as CallHandler

    await expect(firstValueFrom(interceptor.intercept(executionContext, next))).resolves.toEqual({
      organizationId: 'org-1',
    })

    expect(auditService.createLog).toHaveBeenCalledWith(
      expect.objectContaining({
        actorId: 'user-1',
        actorEmail: 'admin@example.com',
        organizationId: 'org-1',
        action: AuditAction.READ,
        targetType: AuditTarget.RUNNER,
        targetId: 'regionId:region-1',
        source: 'agent',
        userAgent: 'boxlite-agent-test',
        metadata: {
          surface: 'admin_runners',
          query: { regionId: 'region-1' },
        },
      }),
      expect.any(Number),
    )
    expect(auditService.updateLog).toHaveBeenCalledWith(
      'audit-1',
      {
        organizationId: 'org-1',
        targetId: 'regionId:region-1',
        statusCode: 200,
      },
      5000,
    )
  })

  // A caller authenticated through a system API key (billing, proxy, ...) has
  // no userId — only a role. AuditLog.actorId is NOT NULL with no default, so
  // passing that undefined userId through crashed the insert and turned every
  // audited action such a caller reached into a 500 before the handler ran.
  it('audits an API-key-role caller (no userId) without crashing', async () => {
    const auditContext: AuditContext = {
      action: AuditAction.SUSPEND,
      targetType: AuditTarget.ORGANIZATION,
      targetIdFromRequest: (req) => req.params.organizationId,
    }
    const reflector = { get: jest.fn().mockReturnValue(auditContext) } as unknown as Reflector
    const auditService = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-2' }),
      updateLog: jest.fn().mockResolvedValue({ id: 'audit-2' }),
    }
    const interceptor = new AuditInterceptor(reflector, auditService as any)
    const request = {
      url: '/organizations/org-1/suspend',
      ip: '127.0.0.1',
      params: { organizationId: 'org-1' },
      user: { role: 'billing' },
      get: jest.fn().mockReturnValue(undefined),
    }
    const response = { statusCode: 204 }
    const executionContext = {
      getHandler: jest.fn(),
      switchToHttp: () => ({
        getRequest: () => request,
        getResponse: () => response,
      }),
    } as unknown as ExecutionContext
    const next = { handle: jest.fn().mockReturnValue(of(undefined)) } as unknown as CallHandler

    await expect(firstValueFrom(interceptor.intercept(executionContext, next))).resolves.toBeUndefined()

    expect(auditService.createLog).toHaveBeenCalledWith(
      expect.objectContaining({
        actorId: 'api-role:billing',
        actorEmail: '',
        organizationId: undefined,
      }),
      expect.any(Number),
    )
  })

  it('measures audit preparation separately from a failing downstream handler', async () => {
    const exporter = new InMemorySpanExporter()
    trace.setGlobalTracerProvider(new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(exporter)] }))
    const auditContext: AuditContext = { action: AuditAction.CREATE, targetType: AuditTarget.BOX }
    const auditService = {
      createLog: jest.fn().mockResolvedValue({ id: 'audit-1' }),
      updateLog: jest.fn().mockResolvedValue(undefined),
    }
    const interceptor = new AuditInterceptor({ get: () => auditContext } as any, auditService as any)
    const request = {
      url: '/boxes',
      user: { userId: 'user-1', email: 'user@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const executionContext = {
      getHandler: jest.fn(),
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => ({ statusCode: 500 }) }),
    } as unknown as ExecutionContext
    const failure = new Error('handler failed')

    await expect(
      firstValueFrom(interceptor.intercept(executionContext, { handle: () => throwError(() => failure) })),
    ).rejects.toBe(failure)

    const span = exporter.getFinishedSpans().find((span) => span.name === 'audit.request_prepare')
    expect(span?.attributes).toMatchObject({ 'audit.async_writes': false })
    expect(span?.status.code).toBe(SpanStatusCode.OK)
  })
})

describe('AuditInterceptor asynchronous writes', () => {
  it('runs the handler and returns its result before the pending INSERT finishes', async () => {
    const auditContext: AuditContext = { action: AuditAction.CREATE, targetType: AuditTarget.BOX }
    let finishInsert!: (value: AuditLog) => void
    const pendingInsert = new Promise<AuditLog>((resolve) => (finishInsert = resolve))
    const auditService = {
      asyncWritesEnabled: true,
      createLogAsync: jest.fn().mockReturnValue(pendingInsert),
      updateLogAsync: jest.fn().mockResolvedValue(undefined),
    }
    const interceptor = new AuditInterceptor({ get: () => auditContext } as any, auditService as any)
    const request = {
      url: '/boxes',
      user: { userId: 'user-1', email: 'user@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const context = {
      getHandler: jest.fn(),
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => ({ statusCode: 201 }) }),
    } as unknown as ExecutionContext
    const handle = jest.fn().mockReturnValue(of({ id: 'box-1' }))

    const result = firstValueFrom(interceptor.intercept(context, { handle } as unknown as CallHandler))
    await expect(result).resolves.toEqual({ id: 'box-1' })
    expect(handle).toHaveBeenCalledTimes(1)
    expect(auditService.updateLogAsync).toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({ statusCode: 201 }),
      pendingInsert,
    )
    finishInsert(new AuditLog({ actorId: 'user-1', actorEmail: '', action: AuditAction.CREATE }))
  })

  it('captures a fast response once and never destroys it on late lease loss', async () => {
    const auditContext: AuditContext = {
      action: AuditAction.EXECUTE,
      targetType: AuditTarget.BOX,
      completion: 'response',
    }
    let finishInsert!: (value: AuditLog) => void
    const pendingInsert = new Promise<AuditLog>((resolve) => (finishInsert = resolve))
    const leaseController = new AbortController()
    const lease = {
      signal: leaseController.signal,
      ready: Promise.resolve(),
      complete: jest.fn().mockResolvedValue(undefined),
    }
    const auditService = {
      asyncWritesEnabled: true,
      createLogAsync: jest.fn().mockReturnValue(pendingInsert),
      leasePendingLog: jest.fn().mockReturnValue(lease),
    }
    const interceptor = new AuditInterceptor({ get: () => auditContext } as any, auditService as any)
    const request = {
      url: '/boxes/box-1/exec',
      user: { userId: 'user-1', email: 'user@example.com', organizationId: 'org-1' },
      get: jest.fn(),
    }
    const response = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableFinished: true,
      destroy: jest.fn(),
      destroyed: false,
    })
    const context = {
      getHandler: jest.fn(),
      switchToHttp: () => ({ getRequest: () => request, getResponse: () => response }),
    } as unknown as ExecutionContext

    const result = firstValueFrom(interceptor.intercept(context, { handle: () => of(undefined) }))
    await expect(result).resolves.toBeUndefined()
    expect(response.listenerCount('finish')).toBe(1)

    response.emit('finish')
    response.emit('close')
    leaseController.abort(new Error('late lease loss'))
    expect(lease.complete).toHaveBeenCalledTimes(1)
    expect(response.destroy).not.toHaveBeenCalled()
    finishInsert(new AuditLog({ actorId: 'user-1', actorEmail: '', action: AuditAction.EXECUTE }))
  })
})
