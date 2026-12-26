/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Module } from '@nestjs/common'
import { TypeOrmModule } from '@nestjs/typeorm'
import { EncryptionModule } from '../encryption/encryption.module'
import { RedisLockProvider } from '../box/common/redis-lock.provider'
import { OrganizationWebhook } from './entities/organization-webhook.entity'
import { WebhookCallbackController } from './controllers/webhook-callback.controller'
import { WebhookCallbackService } from './services/webhook-callback.service'
import { WebhookService } from './services/webhook.service'
import { WebhookController } from './controllers/webhook.controller'
import { WebhookEventHandlerService } from './services/webhook-event-handler.service'
import { OrganizationModule } from '../organization/organization.module'
import { TypedConfigModule } from '../config/typed-config.module'
import { AuthModule } from '../auth/auth.module'

@Module({
  imports: [
    OrganizationModule,
    TypedConfigModule,
    AuthModule,
    EncryptionModule,
    TypeOrmModule.forFeature([OrganizationWebhook]),
  ],
  controllers: [WebhookController, WebhookCallbackController],
  providers: [WebhookService, WebhookEventHandlerService, WebhookCallbackService, RedisLockProvider],
  exports: [WebhookService],
})
export class WebhookModule {}
