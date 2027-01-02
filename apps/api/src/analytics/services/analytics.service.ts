/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AccountFacts, AccountFactsService, OrganizationRefresh } from './account-facts.service'
import { AnalyticsConsentService, AnalyticsSubjects } from './analytics-consent.service'
import { Injectable, Logger, OnApplicationShutdown } from '@nestjs/common'
import { OnEvent } from '@nestjs/event-emitter'
import { BoxEvents } from '../../box/constants/box-events.constants'
import { BoxCreatedEvent } from '../../box/events/box-create.event'
import { BoxDesiredStateUpdatedEvent } from '../../box/events/box-desired-state-updated.event'
import { BoxDestroyedEvent } from '../../box/events/box-destroyed.event'
import { BoxInboundModeUpdatedEvent } from '../../box/events/box-inbound-mode-updated.event'
import { BoxStartedEvent } from '../../box/events/box-started.event'
import { BoxStateUpdatedEvent } from '../../box/events/box-state-updated.event'
import { BoxStoppedEvent } from '../../box/events/box-stopped.event'
import type { PostHog } from 'posthog-node'
import { ConsentBoundPostHog } from './consent-bound-posthog'
import { TypedConfigService } from '../../config/typed-config.service'
import { subscribeBusinessEvents } from '../../common/utils/business-event.util'
import { OrganizationEvents } from '../../organization/constants/organization-events.constant'
import { logSignupAttributionSkip, signupAttributionEvent } from '../signup-attribution-log'
import { posthogUpstream } from '../posthog-upstream'

// The Proxy reports every forwarded request and may be up to 7 days late, so a claim outlives that.
const tunnelHourSeconds = 8 * 24 * 60 * 60

/** The organization and UTC hour that share one PostHog tunnel event; undefined for any other event. */
function tunnelHourKey(properties: Record<string, unknown> | undefined, occurredAt: Date): string | undefined {
  if (properties?.['event.name'] !== 'cloud.feature.use' || properties['feature.name'] !== 'tunnel') return
  return `analytics:tunnel-use:${properties['organization.id']}:${occurredAt.toISOString().slice(0, 13)}`
}

type OrganizationChange = {
  organizationId: string
  userId: string
  isDefaultForAuthenticatedUser?: boolean
}

@Injectable()
export class AnalyticsService implements OnApplicationShutdown {
  private readonly logger = new Logger(AnalyticsService.name)
  private readonly posthog?: ConsentBoundPostHog
  private readonly unsubscribe?: () => void

  private readonly pending = new Set<Promise<unknown>>()
  private closing = false

  get enabled(): boolean {
    return !!this.posthog
  }

  constructor(
    private readonly configService: TypedConfigService,
    private readonly consent: AnalyticsConsentService,
    private readonly accountFacts: AccountFactsService,
  ) {
    const apiKey = this.configService.get('posthog.apiKey')
    const host = this.configService.get('posthog.host')
    if (!apiKey || !host) return

    this.posthog = new ConsentBoundPostHog(apiKey, {
      host: posthogUpstream(host, 'api'),
      requestTimeout: 1200,
      fetchRetryCount: 0,
    })
    this.posthog.on('error', () => this.logger.warn('PostHog analytics delivery failed'))
    this.unsubscribe = subscribeBusinessEvents((attributes) => {
      // A renewed token or a reused session is not a sign-in. The log keeps it.
      if (attributes['auth.new_sign_in'] === 'false') return
      const accountEvent = attributes['event.name'] === 'user.login' || attributes['event.name'] === 'user.registration'
      const targetUser = accountEvent ? attributes['correlation.id'] : undefined
      const userId = attributes['user.id'] || targetUser
      const organizationId = attributes['organization.id']
      if (!accountEvent && !organizationId) return
      if (['user', 'admin'].includes(attributes['actor.kind']) && !attributes['user.id']) return
      this.capture(
        {
          event: attributes['event.name'],
          uuid: attributes['event.id'],
          distinctId: userId || `${attributes['actor.kind'] || 'anonymous'}:${attributes['correlation.id']}`,
          timestamp: new Date(attributes['event.timestamp']),
          groups: organizationId ? { organization: organizationId } : undefined,
          options: { process_person_profile: !!userId },
          properties: {
            ...attributes,
            ...(attributes['event.name'].startsWith('cloud.')
              ? { cloud_metrics_schema: '1' }
              : { activity_schema: '1' }),
          },
        },
        {
          users: [...new Set([userId, targetUser].filter((id): id is string => !!id))],
          organizations: organizationId ? [organizationId] : [],
        },
        attributes['ci.job_created_at'] ? new Date(attributes['ci.job_created_at']) : undefined,
      )
    })
  }

  capture(event: Parameters<PostHog['capture']>[0], subjects: AnalyticsSubjects, consentSince?: Date): void {
    const client = this.posthog
    const onSkip = event.event === signupAttributionEvent ? logSignupAttributionSkip : undefined
    if (!client) return onSkip?.('analytics_disabled')
    if (this.closing) return onSkip?.('shutdown_in_progress')
    if (!subjects.users.length && !subjects.organizations.length) return onSkip?.('no_subjects')
    const occurredAt = event.timestamp ?? new Date()
    const { distinctId } = event
    const identified =
      !!distinctId && subjects.users.includes(distinctId) && event.options?.process_person_profile !== false
    const deliver = (facts?: AccountFacts) =>
      client.deliver({
        ...event,
        timestamp: occurredAt,
        properties: {
          ...event.properties,
          environment: this.configService.get('posthog.environment'),
          ...(facts && { $set: facts }),
        },
      })
    this.track(
      this.consent.dispatch(
        subjects,
        consentSince ?? occurredAt,
        async () => {
          const tunnelHour = tunnelHourKey(event.properties, occurredAt)
          if (tunnelHour) return this.consent.deliverOnce(tunnelHour, tunnelHourSeconds, deliver)
          await (identified ? this.accountFacts.attach(distinctId, deliver) : deliver())
          if (event.event === 'org.active') {
            await this.identifyOrganizations(client, subjects.organizations, 'activity')
          }
          // Only registration success runs after the outer transaction commits.
          if (event.event === 'user.registration' && event.properties?.['event.outcome'] === 'success') {
            await this.identifyOrganizations(client, subjects.organizations, 'change')
          }
        },
        onSkip,
        event.event === signupAttributionEvent ? 'signup' : 'product',
      ),
    )
  }

  @OnEvent(OrganizationEvents.CREATOR_CHANGED)
  organizationChanged({ organizationId, userId, isDefaultForAuthenticatedUser }: OrganizationChange): void {
    const client = this.posthog
    if (!client || this.closing || !organizationId || !userId) return
    const subjects = { users: [userId], organizations: [organizationId] }
    this.track(
      this.consent.dispatch(subjects, new Date(), () =>
        this.identifyOrganizations(client, subjects.organizations, 'change', isDefaultForAuthenticatedUser),
      ),
    )
  }

  private track(attempt: Promise<unknown>): void {
    const delivery = attempt.catch(() => this.logger.warn('PostHog analytics capture failed'))
    this.pending.add(delivery)
    void delivery.finally(() => this.pending.delete(delivery))
  }

  /** The caller has already checked consent for these organizations. */
  private async identifyOrganizations(
    client: ConsentBoundPostHog,
    organizationIds: string[],
    trigger: OrganizationRefresh,
    isDefaultForAuthenticatedUser?: boolean,
  ): Promise<void> {
    const environment = this.configService.get('posthog.environment')
    for (const groupKey of organizationIds) {
      const deliver = (facts: object) =>
        client.deliver({
          event: '$groupidentify',
          distinctId: `$organization_${groupKey}`,
          properties: { $group_type: 'organization', $group_key: groupKey, $group_set: { ...facts, environment } },
        })
      await this.accountFacts.identifyOrganization(
        groupKey,
        (facts) =>
          deliver({
            ...facts,
            ...(isDefaultForAuthenticatedUser !== undefined && {
              is_default_for_authenticated_user: isDefaultForAuthenticatedUser,
            }),
          }),
        trigger,
      )
      await this.accountFacts.identifyPlan(groupKey, deliver, trigger)
    }
  }

  async onApplicationShutdown(): Promise<void> {
    this.closing = true
    this.unsubscribe?.()
    await Promise.allSettled(this.pending)
    try {
      await this.posthog?.shutdown(5000)
    } catch {
      this.logger.warn('PostHog analytics shutdown failed')
    }
  }

  @OnEvent(BoxEvents.CREATED)
  async handleBoxCreatedEvent(event: BoxCreatedEvent) {
    this.logger.debug(`Box created: ${JSON.stringify(event)}`)
  }

  @OnEvent(BoxEvents.STARTED)
  async handleBoxStartedEvent(event: BoxStartedEvent) {
    this.logger.debug(`Box started: ${JSON.stringify(event)}`)
  }

  @OnEvent(BoxEvents.STOPPED)
  async handleBoxStoppedEvent(event: BoxStoppedEvent) {
    this.logger.debug(`Box stopped: ${JSON.stringify(event)}`)
  }

  @OnEvent(BoxEvents.DESTROYED)
  async handleBoxDestroyedEvent(event: BoxDestroyedEvent) {
    this.logger.debug(`Box destroyed: ${JSON.stringify(event)}`)
  }

  @OnEvent(BoxEvents.INBOUND_MODE_UPDATED)
  async handleBoxInboundModeUpdatedEvent(event: BoxInboundModeUpdatedEvent) {
    this.logger.debug(`Box inbound mode updated: ${JSON.stringify(event)}`)
  }

  @OnEvent(BoxEvents.DESIRED_STATE_UPDATED)
  async handleBoxDesiredStateUpdatedEvent(event: BoxDesiredStateUpdatedEvent) {
    this.logger.debug(`Box desired state updated: ${JSON.stringify(event)}`)
  }

  @OnEvent(BoxEvents.STATE_UPDATED)
  async handleBoxStateUpdatedEvent(event: BoxStateUpdatedEvent) {
    this.logger.debug(`Box state updated: ${JSON.stringify(event)}`)
  }
}
