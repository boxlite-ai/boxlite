/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, NotFoundException, OnModuleInit, ServiceUnavailableException } from '@nestjs/common'
import { ApiException, ApplicationOut, AppPortalCapability, Svix } from 'svix'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../box/constants/box.constants'
import { TypedConfigService } from '../../config/typed-config.service'
import { Organization } from '../../organization/entities/organization.entity'
import { OrganizationService } from '../../organization/services/organization.service'

function applicationFor(organization: Organization) {
  // Svix rejects control characters and empty application names.
  const name = organization.name.replace(/\p{Cc}/gu, ' ').trim()
  return { uid: organization.id, name: name || organization.id }
}

// Two first requests can race to insert the same application UID. A second
// request finds the winner. Preserve any event ID so a duplicate stays a conflict.
async function retryApplicationConflict<T>(request: () => Promise<T>): Promise<T> {
  try {
    return await request()
  } catch (error) {
    if (!(error instanceof ApiException) || error.code !== 409) throw error
    return request()
  }
}

@Injectable()
export class WebhookService implements OnModuleInit {
  private readonly logger = new Logger(WebhookService.name)
  private svix: Svix | null = null
  private callbackClient: Svix | null = null

  constructor(
    private readonly configService: TypedConfigService,
    private readonly organizations: OrganizationService,
  ) {}

  onModuleInit() {
    const token = this.configService.get('webhook.authToken')
    if (!token) {
      this.logger.warn('SVIX_AUTH_TOKEN not configured, webhook service disabled')
      return
    }
    const serverUrl = this.configService.get('webhook.serverUrl')
    this.svix = new Svix(token, { serverUrl: serverUrl || undefined })
    this.callbackClient = new Svix(token, { serverUrl: serverUrl || undefined, requestTimeout: 8000 })
    this.logger.log('Svix webhook service initialized')
  }

  isEnabled(): boolean {
    return this.svix !== null
  }

  getCallbackClient(): Svix {
    return this.requireSvix(this.callbackClient)
  }

  private requireSvix(client = this.svix): Svix {
    if (!client) {
      throw new ServiceUnavailableException({
        code: 'webhooks_disabled',
        message: 'Webhooks are disabled on this deployment.',
      })
    }
    return client
  }

  async getOrCreateApplication(organization: Organization, svix = this.requireSvix()): Promise<ApplicationOut> {
    return retryApplicationConflict(() => svix.application.getOrCreate(applicationFor(organization)))
  }

  async sendWebhook(organizationId: string, eventType: string, payload: unknown, eventId?: string): Promise<void> {
    const svix = this.svix
    if (!svix || !organizationId || organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) return

    const organization = await this.organizations.findOne(organizationId, true)
    if (!organization) return

    const application = applicationFor(organization)
    await retryApplicationConflict(() =>
      svix.message.create(application.uid, { application, eventType, payload, eventId }),
    )
  }

  async getMessageAttempts(organizationId: string, messageId: string): Promise<any[]> {
    const svix = this.requireSvix()
    try {
      const attempts = await svix.messageAttempt.listByMsg(organizationId, messageId)
      return attempts.data
    } catch (error) {
      this.logger.error(`Failed to get message attempts for message ${messageId}:`, error)
      throw error
    }
  }

  async getAppPortalAccess(organization: Organization): Promise<{ token: string; url: string }> {
    const svix = this.requireSvix()
    const application = applicationFor(organization)
    try {
      return await retryApplicationConflict(() =>
        svix.authentication.appPortalAccess(application.uid, {
          application,
          capabilities: [
            AppPortalCapability.ViewBase,
            AppPortalCapability.ManageEndpoint,
            AppPortalCapability.CreateAttempts,
          ],
        }),
      )
    } catch (error) {
      if (error instanceof ApiException && error.code === 404) {
        throw new NotFoundException(`Organization ${organization.id} not found in Svix`)
      }
      throw error
    }
  }
}
