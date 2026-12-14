/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  applyDecorators,
  CallHandler,
  ExecutionContext,
  Injectable,
  NestInterceptor,
  SetMetadata,
  UseInterceptors,
} from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { Request } from 'express'
import { defer, finalize, Observable, tap } from 'rxjs'
import { AUDIT_TARGET_ID } from '../../audit/decorators/audit.decorator'
import { requestContext } from '../../common/decorators/user-context.decorator'
import { BusinessEventBoxSpec } from '../../common/utils/business-event.util'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { beginBoxOperation } from '../utils/box-operation.util'
import { requestTiming } from '../../common/utils/request-timing.util'

export const ON_BOX_STARTED = Symbol('on_box_started')

const READINESS_OPERATION = Symbol('readiness_operation')

// Interceptors run before the validation pipe, so the body is the raw request
// JSON. Finite numbers pass through unchanged; anything else, including a
// missing field, yields no spec attribute.
function requestedBoxSpec(body: unknown): BusinessEventBoxSpec | undefined {
  if (typeof body !== 'object' || body === null) return undefined
  const { cpus, memory_mib, disk_size_gb } = body as Record<string, unknown>
  const spec: BusinessEventBoxSpec = {}
  if (typeof cpus === 'number' && Number.isFinite(cpus)) spec.cpus = cpus
  if (typeof memory_mib === 'number' && Number.isFinite(memory_mib)) spec.memoryMib = memory_mib
  if (typeof disk_size_gb === 'number' && Number.isFinite(disk_size_gb)) spec.diskGb = disk_size_gb
  return Object.keys(spec).length > 0 ? spec : undefined
}

@Injectable()
export class BoxReadinessInterceptor implements NestInterceptor {
  constructor(private readonly reflector: Reflector) {}

  intercept(context: ExecutionContext, next: CallHandler): Observable<unknown> {
    const kind = this.reflector.get<'create' | 'start'>(READINESS_OPERATION, context.getHandler())
    if (!kind) return next.handle()
    const request = context.switchToHttp().getRequest<
      Request & {
        user?: OrganizationAuthContext
        [AUDIT_TARGET_ID]?: string
        [ON_BOX_STARTED]?: () => void
      }
    >()
    if (!request.user?.organizationId) return next.handle()
    const finish = beginBoxOperation({
      kind,
      organizationId: request.user.organizationId,
      ctx: requestContext(request),
      scope: 'rest_api',
      boxSpec: kind === 'create' ? requestedBoxSpec(request.body) : undefined,
      timing: requestTiming(request),
    })
    let confirmedAt: number | undefined
    request[ON_BOX_STARTED] = () => {
      confirmedAt ??= performance.now()
    }
    return defer(() => next.handle()).pipe(
      tap({
        next: () => finish({ outcome: 'success', boxId: request[AUDIT_TARGET_ID], confirmedAt }),
        error: (error) => finish({ outcome: 'exception', error, boxId: request[AUDIT_TARGET_ID] }),
      }),
      finalize(() => finish({ outcome: 'cancelled', boxId: request[AUDIT_TARGET_ID] })),
    )
  }
}

/** Only attach to handlers that wait for STARTED before returning success. */
export const ObserveBoxReadiness = (kind: 'create' | 'start') =>
  applyDecorators(SetMetadata(READINESS_OPERATION, kind), UseInterceptors(BoxReadinessInterceptor))
