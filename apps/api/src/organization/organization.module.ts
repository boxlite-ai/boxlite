/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { OnboardingController } from './controllers/onboarding.controller'
import { CancellationFeedbackController } from './controllers/cancellation-feedback.controller'
import { CancellationFeedbackService } from './services/cancellation-feedback.service'
import { CouponClaimsController } from './controllers/coupon-claims.controller'
import { ExperimentalFeatureRequestsController } from './controllers/experimental-feature-requests.controller'
import { CouponClaimsService } from './services/coupon-claims.service'
import { OnboardingService } from './services/onboarding.service'
import { QuickstartPromptDraft, QuickstartPromptHandoff } from './entities/quickstart-prompt.entity'
import { Module } from '@nestjs/common'
import { TypeOrmModule } from '@nestjs/typeorm'
import { OrganizationController } from './controllers/organization.controller'
import { OrganizationRoleController } from './controllers/organization-role.controller'
import { OrganizationUserController } from './controllers/organization-user.controller'
import { OrganizationInvitationController } from './controllers/organization-invitation.controller'
import { Organization } from './entities/organization.entity'
import { OrganizationRole } from './entities/organization-role.entity'
import { OrganizationUser } from './entities/organization-user.entity'
import { OrganizationInvitation } from './entities/organization-invitation.entity'
import { OrganizationService } from './services/organization.service'
import { OrganizationBoxLimitsService } from './services/organization-box-limits.service'
import { OrganizationRoleService } from './services/organization-role.service'
import { OrganizationUserService } from './services/organization-user.service'
import { OrganizationInvitationService } from './services/organization-invitation.service'
import { UserModule } from '../user/user.module'
import { Box } from '../box/entities/box.entity'
import { Volume } from '../box/entities/volume.entity'
import { RedisLockProvider } from '../box/common/redis-lock.provider'
import { DataSource } from 'typeorm'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { BoxRepository } from '../box/repositories/box.repository'
import { BoxLookupCacheInvalidationService } from '../box/services/box-lookup-cache-invalidation.service'
import { TypedConfigService } from '../config/typed-config.service'
import { RegionModule } from '../region/region.module'
import { OrganizationRegionController } from './controllers/organization-region.controller'
import { EncryptionModule } from '../encryption/encryption.module'
import { UsageModule } from '../usage/usage.module'
import { UsageController } from '../usage/controllers/usage.controller'

@Module({
  imports: [
    UserModule,
    RegionModule,
    TypeOrmModule.forFeature([
      Organization,
      QuickstartPromptDraft,
      QuickstartPromptHandoff,
      OrganizationRole,
      OrganizationUser,
      OrganizationInvitation,
      Box,
      Volume,
    ]),
    EncryptionModule,
    UsageModule,
  ],
  controllers: [
    CancellationFeedbackController,
    CouponClaimsController,
    ExperimentalFeatureRequestsController,
    OnboardingController,
    OrganizationController,
    OrganizationRoleController,
    OrganizationUserController,
    OrganizationInvitationController,
    OrganizationRegionController,
    UsageController,
  ],
  providers: [
    CancellationFeedbackService,
    CouponClaimsService,
    OnboardingService,
    OrganizationBoxLimitsService,
    OrganizationService,
    OrganizationRoleService,
    OrganizationUserService,
    OrganizationInvitationService,
    RedisLockProvider,
    BoxLookupCacheInvalidationService,
    {
      provide: BoxRepository,
      inject: [DataSource, EventEmitter2, BoxLookupCacheInvalidationService, TypedConfigService],
      useFactory: (
        dataSource: DataSource,
        eventEmitter: EventEmitter2,
        boxLookupCacheInvalidationService: BoxLookupCacheInvalidationService,
        configService: TypedConfigService,
      ) => new BoxRepository(dataSource, eventEmitter, boxLookupCacheInvalidationService, configService),
    },
  ],
  exports: [
    OrganizationService,
    OrganizationBoxLimitsService,
    OrganizationRoleService,
    OrganizationUserService,
    OrganizationInvitationService,
  ],
})
export class OrganizationModule {}
