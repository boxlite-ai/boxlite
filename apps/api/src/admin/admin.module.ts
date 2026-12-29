/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Module } from '@nestjs/common'
import { AdminRunnerController } from './controllers/runner.controller'
import { AdminBoxController } from './controllers/box.controller'
import { AdminProviderController } from './controllers/provider.controller'
import { AdminOrganizationOverviewService } from './services/organization-overview.service'
import { AdminPlatformOverviewService } from './services/platform-overview.service'
import { BoxModule } from '../box/box.module'
import { RegionModule } from '../region/region.module'
import { OrganizationModule } from '../organization/organization.module'
import { TypeOrmModule } from '@nestjs/typeorm'
import { Region } from '../region/entities/region.entity'
import { Runner } from '../box/entities/runner.entity'
import { Box } from '../box/entities/box.entity'
import { Job } from '../box/entities/job.entity'
import { Organization } from '../organization/entities/organization.entity'
import { OrganizationUser } from '../organization/entities/organization-user.entity'
import { User } from '../user/user.entity'
import { BoxUsagePeriod } from '../usage/entities/box-usage-period.entity'
import { BoxUsagePeriodArchive } from '../usage/entities/box-usage-period-archive.entity'
import { AdminOrganizationActivationService } from './services/organization-activation.service'
import { AdminUsageController } from './controllers/usage.controller'
import { AdminUsageService } from './services/usage.service'
import { AdminOrganizationNestedVirtualizationController } from './controllers/organization-nested-virtualization.controller'
import { AdminOrganizationNativeVmmController } from './controllers/organization-native-vmm.controller'
import { AdminOrganizationAppHostingPermissionsController } from './controllers/organization-app-hosting-permissions.controller'
import { AdminOrganizationRuntimeLogsController } from './controllers/organization-runtime-logs.controller'

@Module({
  imports: [
    BoxModule,
    RegionModule,
    OrganizationModule,
    TypeOrmModule.forFeature([
      Region,
      Runner,
      Box,
      Job,
      Organization,
      OrganizationUser,
      User,
      BoxUsagePeriod,
      // No service here injects its repository — the organization overview reads it through
      // the snapshot transaction's entity manager, which needs the entity's metadata in the
      // DataSource rather than a provider in this injector. UsageModule already puts it
      // there under `autoLoadEntities` (app.module.ts); listing it again is what keeps this
      // module's own read from depending on another module's registration list.
      BoxUsagePeriodArchive,
    ]),
  ],
  controllers: [
    AdminRunnerController,
    AdminBoxController,
    AdminProviderController,
    AdminUsageController,
    AdminOrganizationNestedVirtualizationController,
    AdminOrganizationNativeVmmController,
    AdminOrganizationAppHostingPermissionsController,
    AdminOrganizationRuntimeLogsController,
  ],
  providers: [
    AdminOrganizationOverviewService,
    AdminPlatformOverviewService,
    AdminOrganizationActivationService,
    AdminUsageService,
  ],
})
export class AdminModule {}
