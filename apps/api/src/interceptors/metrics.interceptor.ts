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
import { OnboardingDto } from '../organization/dto/onboarding.dto'
import { OrganizationDto } from '../organization/dto/organization.dto'
import { TypedConfigService } from '../config/typed-config.service'

type RequestWithUser = Request<Record<string, string>> & { user?: { userId: string } }

@Injectable()
export class MetricsInterceptor implements NestInterceptor {
  private readonly logger = new Logger(MetricsInterceptor.name)

  constructor(
    private readonly configService: TypedConfigService,
    private readonly analytics: AnalyticsService,
  ) {}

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

  /** Puts what the person just saved on the organization's PostHog profile. */
  private identifyOrganization(request: RequestWithUser, answer: any) {
    switch (`${request.method} ${request.route.path}`) {
      case 'POST /api/organizations': {
        const { id, name, createdAt, isDefaultForAuthenticatedUser }: OrganizationDto = answer
        this.setOrganizationProperties(request, id, {
          name,
          created_at: createdAt,
          is_default_for_authenticated_user: isDefaultForAuthenticatedUser,
        })
        break
      }
      case 'PUT /api/organizations/:organizationId/onboarding': {
        // The free-text note in the same answer stays in PostgreSQL.
        const { useCase }: OnboardingDto = answer
        this.setOrganizationProperties(request, request.params.organizationId, { use_case: useCase })
        break
      }
    }
  }

  private setOrganizationProperties(request: RequestWithUser, groupKey: string, properties: Record<string, unknown>) {
    this.analytics.groupIdentify(
      {
        groupType: 'organization',
        groupKey,
        properties: { ...properties, environment: this.configService.get('posthog.environment') },
      },
      request.user?.userId ? [request.user.userId] : [],
    )
  }
}
