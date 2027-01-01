/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Module } from '@nestjs/common'
import { BoxSecretCleanupService } from './services/box-secret-cleanup.service'
import { OrgSecretRetirementService } from './services/org-secret-retirement.service'
import { SecretCredentialService } from './services/secret-credential.service'
import { SecretCredentialController } from './controllers/secret-credential.controller'
import { DataSource } from 'typeorm'
import { BoxMetricController } from './controllers/box-metric.controller'
import { BoxSecretBindingsController } from './controllers/box-secret-bindings.controller'
import { BoxController } from './controllers/box.controller'
import { FeatureUsageController } from './controllers/feature-usage.controller'
import { BoxLogController } from './controllers/box-log.controller'
import { BoxService } from './services/box.service'
import { BoxRuntimeOperationsService } from './services/box-runtime-operations.service'
import { SecretServerClient } from './services/secret-server-client'
import { BoxExitCodeService } from './services/box-exit-code.service'
import { TypeOrmModule } from '@nestjs/typeorm'
import { Box } from './entities/box.entity'
import { UserModule } from '../user/user.module'
import { RunnerService } from './services/runner.service'
import { RunnerCapabilityCacheService } from './services/runner-capability-cache.service'
import { Runner } from './entities/runner.entity'
import { RunnerController } from './controllers/runner.controller'
import { BoxManager } from './managers/box.manager'
import { BoxMigrationManager } from './managers/box-migration.manager'
import { RedisLockProvider } from './common/redis-lock.provider'
import { OrganizationModule } from '../organization/organization.module'
import { BoxWarmPoolService } from './services/box-warm-pool.service'
import { WarmPool } from './entities/warm-pool.entity'
import { PreviewController } from './controllers/preview.controller'
import { VolumeController } from './controllers/volume.controller'
import { VolumeService } from './services/volume.service'
import { FilestoreInstanceResolver } from './services/filestore-instance.resolver'
import { VolumeManager } from './managers/volume.manager'
import { Volume } from './entities/volume.entity'
import { VolumeSubscriber } from './subscribers/volume.subscriber'
import { RunnerSubscriber } from './subscribers/runner.subscriber'
import { RunnerAdapterFactory } from './runner-adapter/runnerAdapter'
import { BoxStartAction } from './managers/box-actions/box-start.action'
import { BoxStopAction } from './managers/box-actions/box-stop.action'
import { BoxDestroyAction } from './managers/box-actions/box-destroy.action'
import { ProxyCredentialCipher } from './outbound-proxy/proxy-credential-cipher'
import { ProxyWorkController } from './controllers/proxy-work.controller'
import { ProxyWorkStore } from './outbound-proxy/proxy-work.store'
import { BoxRepository } from './repositories/box.repository'
import { RegionModule } from '../region/region.module'
import { ImageModule } from '../image/image.module'
import { Region } from '../region/entities/region.entity'
import { JobController } from './controllers/job.controller'
import { JobService } from './services/job.service'
import { JobStateHandlerService } from './services/job-state-handler.service'
import { Job } from './entities/job.entity'
import { BoxLookupCacheInvalidationService } from './services/box-lookup-cache-invalidation.service'
import { TypedConfigService } from '../config/typed-config.service'
import { BoxAccessGuard } from './guards/box-access.guard'
import { RegionRunnerAccessGuard } from './guards/region-runner-access.guard'
import { RegionBoxAccessGuard } from './guards/region-box-access.guard'
import { ProxyGuard } from './guards/proxy.guard'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { BoxLastActivity } from './entities/box-last-activity.entity'
import { BoxMigration } from './entities/box-migration.entity'
import { BoxActivityService } from './services/box-activity.service'
import { BoxStateWaiterService } from './services/box-state-waiter.service'
import { BoxAutoResumeService } from './services/box-auto-resume.service'
import { BoxMigrationService } from './services/box-migration.service'
import { BillingSnapshots } from './services/billing-snapshots'
import { BoxBillingStateService } from './services/box-billing-state.service'
import { BoxMigrationJobReceiver } from './services/box-migration-job-receiver.service'
import { Tunnel } from './entities/tunnel.entity'
import { Domain } from './entities/domain.entity'
import { DomainService } from './services/domain.service'
import { CustomDomainMaintenanceController } from './controllers/custom-domain-maintenance.controller'
import { ManagedDomainController } from './controllers/managed-domain.controller'
import { CustomDomainController } from './controllers/custom-domain.controller'
import { CustomDomainService } from './services/custom-domain.service'
import { CustomDomainSubscriptionService } from './services/custom-domain-subscription.service'
import { CustomDomainDnsService } from './services/custom-domain-dns.service'
import { CustomDomainGcpService } from './services/custom-domain-gcp.service'
import { CustomDomainWorkflowService } from './services/custom-domain-workflow.service'
import { CustomDomainSchedulerService } from './services/custom-domain-scheduler.service'
import { TunnelService } from './services/tunnel.service'
import { AttachTicketService } from './services/attach-ticket.service'
import { CpuIncidentModule } from './cpu-incidents/cpu-incident.module'
import { MemoryIncidentModule } from './memory-incidents/memory-incident.module'
import { Checkpoint } from './entities/checkpoint.entity'
import { CheckpointService } from './services/checkpoint.service'
import { CheckpointJobReceiver } from './services/checkpoint-job-receiver.service'
import { CheckpointOperation } from './entities/checkpoint-operation.entity'
import { BoxCheckpointState } from './entities/box-checkpoint-state.entity'
import { CheckpointRecoverService } from './services/checkpoint-recover.service'
import { CheckpointArchiveStore } from './stores/checkpoint-archive.store'
import { BoxCreationQuotaService } from './services/box-creation-quota.service'
import { RunnerDiskExpansion } from './entities/runner-disk-expansion.entity'
import { RunnerDiskUsageSample } from './entities/runner-disk-usage-sample.entity'
import { RunnerDiskExpansionService } from './services/runner-disk-expansion.service'
import { GcpDiskClient } from './services/gcp-disk-client'
import { BoxCreationCompensationService } from './services/box-creation-compensation.service'

@Module({
  imports: [
    CpuIncidentModule,
    MemoryIncidentModule,
    UserModule,
    OrganizationModule,
    RegionModule,
    ImageModule,
    TypeOrmModule.forFeature([
      Box,
      Runner,
      WarmPool,
      Volume,
      Region,
      Job,
      BoxLastActivity,
      BoxMigration,
      Tunnel,
      Domain,
      Checkpoint,
      CheckpointOperation,
      BoxCheckpointState,
      RunnerDiskExpansion,
      RunnerDiskUsageSample,
    ]),
  ],
  controllers: [
    ProxyWorkController,
    SecretCredentialController,
    BoxMetricController,
    BoxSecretBindingsController,
    BoxController,
    RunnerController,
    PreviewController,
    VolumeController,
    JobController,
    CustomDomainController,
    ManagedDomainController,
    CustomDomainMaintenanceController,
    FeatureUsageController,
    BoxLogController,
  ],
  providers: [
    {
      provide: ProxyCredentialCipher,
      useFactory: () => new ProxyCredentialCipher(process.env.OUTBOUND_PROXY_REGISTRY_KEYS),
    },
    {
      provide: ProxyWorkStore,
      inject: [DataSource, ProxyCredentialCipher, BoxRepository],
      useFactory: (db: DataSource, cipher: ProxyCredentialCipher, boxes: BoxRepository) =>
        new ProxyWorkStore(db, cipher, (box, previous) => boxes.publishCommittedUpdate(box, previous)),
    },
    BoxSecretCleanupService,
    OrgSecretRetirementService,
    SecretCredentialService,
    SecretServerClient,
    CheckpointService,
    CheckpointArchiveStore,
    CheckpointRecoverService,
    CheckpointJobReceiver,
    BoxService,
    BoxRuntimeOperationsService,
    BoxManager,
    BoxWarmPoolService,
    RunnerService,
    RunnerCapabilityCacheService,
    BoxLookupCacheInvalidationService,
    BoxCreationQuotaService,
    BoxCreationCompensationService,
    RedisLockProvider,
    VolumeService,
    FilestoreInstanceResolver,
    VolumeManager,
    VolumeSubscriber,
    RunnerSubscriber,
    RunnerAdapterFactory,
    BoxStartAction,
    BoxStopAction,
    BoxDestroyAction,
    JobService,
    JobStateHandlerService,
    BoxActivityService,
    BoxExitCodeService,
    BoxStateWaiterService,
    BoxAutoResumeService,
    BoxMigrationService,
    BoxBillingStateService,
    BillingSnapshots,
    BoxMigrationManager,
    BoxMigrationJobReceiver,
    TunnelService,
    DomainService,
    CustomDomainService,
    CustomDomainSubscriptionService,
    CustomDomainDnsService,
    CustomDomainGcpService,
    CustomDomainWorkflowService,
    CustomDomainSchedulerService,
    AttachTicketService,
    RunnerDiskExpansionService,
    GcpDiskClient,
    BoxAccessGuard,
    RegionRunnerAccessGuard,
    RegionBoxAccessGuard,
    ProxyGuard,
    {
      provide: BoxRepository,
      inject: [
        DataSource,
        EventEmitter2,
        BoxLookupCacheInvalidationService,
        TypedConfigService,
        BoxCreationQuotaService,
      ],
      useFactory: (
        dataSource: DataSource,
        eventEmitter: EventEmitter2,
        boxLookupCacheInvalidationService: BoxLookupCacheInvalidationService,
        configService: TypedConfigService,
        creationQuota: BoxCreationQuotaService,
      ) => new BoxRepository(dataSource, eventEmitter, boxLookupCacheInvalidationService, configService, creationQuota),
    },
  ],
  exports: [
    ProxyCredentialCipher,
    ProxyWorkStore,
    OrgSecretRetirementService,
    SecretServerClient,
    CheckpointService,
    CheckpointRecoverService,
    BoxService,
    BoxRuntimeOperationsService,
    TunnelService,
    DomainService,
    AttachTicketService,
    RunnerService,
    RedisLockProvider,
    VolumeService,
    VolumeManager,
    BoxRepository,
    RunnerAdapterFactory,
    BoxActivityService,
    BoxStateWaiterService,
    BoxAutoResumeService,
    BoxCreationQuotaService,
    BoxCreationCompensationService,
  ],
})
export class BoxModule {}
