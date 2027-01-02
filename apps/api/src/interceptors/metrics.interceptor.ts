/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, NestInterceptor, ExecutionContext, CallHandler, Logger } from '@nestjs/common'
import { Observable } from 'rxjs'
import { observeCloudApiOperation } from './cloud-api-operation'
import { tap } from 'rxjs/operators'
import { AnalyticsService } from '../analytics/services/analytics.service'
import { Request } from 'express'
import { OrganizationDto } from '../organization/dto/organization.dto'
import { canonicalOrganizationId } from '../organization/services/organization-access-cache.service'

type RequestWithUser = Request<Record<string, string>> & { user?: { userId: string } }

@Injectable()
export class MetricsInterceptor implements NestInterceptor {
  private readonly logger = new Logger(MetricsInterceptor.name)

  constructor(private readonly analytics: AnalyticsService) {}

  intercept(context: ExecutionContext, next: CallHandler): Observable<any> {
    if (!this.analytics.enabled) {
      return next.handle()
    }

    const request = context.switchToHttp().getRequest()
    const answered = observeCloudApiOperation(request, context.switchToHttp().getResponse(), this.analytics, Date.now())

    return next.handle().pipe(
      tap((answer) => {
        try {
          answered?.(answer)
          this.identifyOrganization(request, answer)
        } catch (error) {
          this.logger.error(error)
        }
      }),
    )
  }

  /** Use the saved organization or authorized route. The active organization can be different. */
  private identifyOrganization(request: RequestWithUser, answer: OrganizationDto) {
    const userId = request.user?.userId
    if (!userId) return
    switch (`${request.method} ${request.route?.path}`) {
      case 'POST /api/organizations':
        return this.analytics.organizationChanged({
          organizationId: answer.id,
          userId,
          isDefaultForAuthenticatedUser: answer.isDefaultForAuthenticatedUser,
        })
      case 'PATCH /api/organizations/:organizationId/name':
        return this.analytics.organizationChanged({ organizationId: canonicalOrganizationId(answer.id), userId })
      case 'PUT /api/organizations/:organizationId/onboarding':
        return this.analytics.organizationChanged({
          organizationId: canonicalOrganizationId(request.params.organizationId),
          userId,
        })
    }
  }
}
