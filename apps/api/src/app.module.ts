/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Module, NestModule, MiddlewareConsumer, RequestMethod, ExecutionContext } from '@nestjs/common'
import { VersionHeaderMiddleware } from './common/middleware/version-header.middleware'
import { FailedAuthRateLimitMiddleware } from './common/middleware/failed-auth-rate-limit.middleware'
import { AppService } from './app.service'
import { RedisConnectionManager } from './common/redis-connection-manager'
import { BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS } from './common/business-redis-options'
import { DatabaseTelemetry } from './common/utils/database-telemetry'
import { DatabasePoolWarmup, poolClientOptions } from './common/utils/database-pool-warmup'
import { UserModule } from './user/user.module'
import { TypeOrmModule } from '@nestjs/typeorm'
import { BoxModule } from './box/box.module'
import { RegistryModule } from './registry/registry.module'
import { AuthModule } from './auth/auth.module'
import { ServeStaticModule } from '@nestjs/serve-static'
import { join } from 'path'
import { setDashboardStaticHeaders } from './serve-static-cache'
import { ApiKeyModule } from './api-key/api-key.module'
import { seconds, ThrottlerModule } from '@nestjs/throttler'
import { RedisModule, getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { ScheduleModule } from '@nestjs/schedule'
import { EventEmitterModule } from '@nestjs/event-emitter'
import { UsageModule } from './usage/usage.module'
import { AnalyticsModule } from './analytics/analytics.module'
import { OrganizationModule } from './organization/organization.module'
import { EmailModule } from './email/email.module'
import { TypedConfigService } from './config/typed-config.service'
import { TypedConfigModule } from './config/typed-config.module'
import { NotificationModule } from './notification/notification.module'
import { WebhookModule } from './webhook/webhook.module'
import { CustomNamingStrategy } from './common/utils/naming-strategy.util'
import { createAdvisoryLockedDataSource } from './database/advisory-locked-migrations'
import { MaintenanceMiddleware } from './common/middleware/maintenance.middleware'
import { AuditModule } from './audit/audit.module'
import { HealthModule } from './health/health.module'
import { StatusSyncModule } from './status-sync/status-sync.module'
import { AnalyticsService } from './analytics/services/analytics.service'
import { OpenFeature } from '@openfeature/server-sdk'
import { OpenFeatureModule } from '@openfeature/nestjs-sdk'
import { OpenFeaturePostHogProvider } from './common/providers/openfeature-posthog.provider'
import { LoggerModule } from 'nestjs-pino'
import { getPinoTransport, swapMessageAndObject } from './common/utils/pino.util'
import { Redis } from 'ioredis'
import { ThrottlerStorageRedisService } from '@nest-lab/throttler-storage-redis'
import { RegionModule } from './region/region.module'
import { BodyParserErrorModule } from './common/modules/body-parser-error.module'
import { AdminModule } from './admin/admin.module'
import { ClickHouseModule } from './clickhouse/clickhouse.module'
import { BoxliteRestModule } from './boxlite-rest/boxlite-rest.module'
import { McpModule } from './mcp/mcp.module'
import { CloudAppModule } from './cloud-app/cloud-app.module'
import { isClusterWorker } from './cluster/cluster-config'
import { workerLogMixin } from './common/utils/pino.util'

function typeOrmModuleOptions(configService: TypedConfigService) {
  // Cluster workers never migrate: the primary runs the batch once, in its
  // init child, before any worker is released. N workers booting concurrently
  // would race on the same migrations.
  const shouldRunMigrations =
    !isClusterWorker() && (configService.get('runMigrations') || !configService.getOrThrow('production'))
  return {
    type: 'postgres' as const,
    host: configService.getOrThrow('database.host'),
    port: configService.getOrThrow('database.port'),
    username: configService.getOrThrow('database.username'),
    password: configService.getOrThrow('database.password'),
    database: configService.getOrThrow('database.database'),
    autoLoadEntities: true,
    migrations: [join(__dirname, 'migrations/**/*-migration.{ts,js}')],
    migrationsTransactionMode: 'each' as const,
    migrationsRun: shouldRunMigrations,
    namingStrategy: new CustomNamingStrategy(),
    manualInitialization: configService.get('skipConnections'),
    ssl: configService.get('database.tls.enabled')
      ? {
          rejectUnauthorized: configService.get('database.tls.rejectUnauthorized'),
        }
      : undefined,
    extra: poolClientOptions(configService.get('database.pool')),
    cache: {
      type: 'ioredis' as const,
      ignoreErrors: true,
      options: configService.getRedisConfig({ keyPrefix: 'typeorm:', commandTimeout: 1_000 }),
    },
    entitySkipConstructor: true,
  }
}

@Module({
  imports: [
    CloudAppModule,
    LoggerModule.forRootAsync({
      useFactory: (configService: TypedConfigService) => {
        const logConfig = configService.get('log')
        const isProduction = configService.get('production')
        return {
          pinoHttp: {
            autoLogging: logConfig.requests.enabled,
            level: logConfig.level,
            redact: ['req.headers.authorization', 'req.body.turnstileToken', 'req.body.token'],
            hooks: {
              logMethod: swapMessageAndObject,
            },
            // One field, so a log line names the worker that wrote it: under
            // cluster the instance is N processes sharing one stream, and
            // pid-flavoured fields are unstable across a container restart.
            mixin: workerLogMixin,
            quietReqLogger: true,
            transport: getPinoTransport(isProduction, logConfig),
          },
        }
      },
      inject: [TypedConfigService],
    }),
    TypedConfigModule.forRoot({
      isGlobal: true,
    }),
    TypeOrmModule.forRootAsync({
      inject: [TypedConfigService],
      useFactory: typeOrmModuleOptions,
      dataSourceFactory: createAdvisoryLockedDataSource,
    }),
    BodyParserErrorModule,
    ServeStaticModule.forRoot({
      rootPath: join(__dirname, '..'),
      exclude: ['/api/{*path}'],
      renderPath: '/runner-amd64',
      serveStaticOptions: {
        cacheControl: false,
      },
    }),
    ServeStaticModule.forRoot({
      rootPath: join(__dirname, '..', 'dashboard'),
      exclude: ['/api/{*path}', '/ingest/{*path}'],
      renderPath: '/',
      serveStaticOptions: {
        // Disable serve-static's own default Cache-Control; setHeaders applies a
        // content-addressed policy: hashed /assets/* immutable-forever, HTML
        // no-cache. Stops the ~600KB bundle re-downloading on every visit.
        cacheControl: false,
        setHeaders: setDashboardStaticHeaders,
      },
    }),
    RedisModule.forRootAsync({
      inject: [TypedConfigService],
      useFactory: (configService: TypedConfigService) => ({
        type: 'single',
        // Commands issued in the same event-loop tick share one socket flush
        // instead of one write per command: on the create path the invalidation
        // DELs and write-through EVALs land together, which is what a
        // saturated Redis queue actually feels. Excluded commands
        // (subscribe/multi/auth/…) keep their direct path, and manual
        // pipelines bypass auto-pipelining entirely. PUBLISH is additionally
        // pinned out of batching (BUSINESS_REDIS_AUTOPYPELINING_IGNORED_
        // COMMANDS): a batch aborted on a partial-reply disconnect drops its
        // remaining commands, and the readiness waiters settle on that
        // publish — a standalone PUBLISH re-sends across the reconnect
        // instead. The throttler instance below stays without batching to
        // keep that change scoped.
        options: configService.getRedisConfig({
          enableAutoPipelining: true,
          autoPipeliningIgnoredCommands: BUSINESS_REDIS_AUTOPYPELINING_IGNORED_COMMANDS,
        }),
      }),
    }),
    RedisModule.forRootAsync(
      {
        inject: [TypedConfigService],
        useFactory: (configService: TypedConfigService) => ({
          type: 'single',
          // Rate-limited endpoints have no catch around the storage INCR: the
          // default 20-retry bound keeps them "slow but successful" across a
          // failover window instead of failing fast to 500s (the business
          // client's fast-fail tradeoff does not apply here).
          options: configService.getRedisConfig({ db: 1, maxRetriesPerRequest: 20 }),
        }),
      },
      'throttler',
    ),
    ThrottlerModule.forRootAsync({
      useFactory: async (redis: Redis, configService: TypedConfigService) => {
        const rateLimit = configService.get('rateLimit')
        const throttlers = [
          { name: 'anonymous', config: rateLimit.anonymous },
          { name: 'failed-auth', config: rateLimit.failedAuth },
          { name: 'authenticated', config: rateLimit.authenticated },
          { name: 'box-create', config: rateLimit.boxCreate },
          { name: 'box-lifecycle', config: rateLimit.boxLifecycle },
          { name: 'box-usage', config: rateLimit.boxUsage },
        ]
          .filter(({ config }) => config.ttl !== undefined && config.limit !== undefined)
          .map(({ name, config }) => ({
            name,
            ttl: seconds(config.ttl),
            limit: config.limit,
          }))

        return {
          throttlers,
          storage: new ThrottlerStorageRedisService(redis),
        }
      },
      inject: [getRedisConnectionToken('throttler'), TypedConfigService],
    }),
    EventEmitterModule.forRoot({
      maxListeners: 100,
    }),
    ApiKeyModule,
    AuthModule,
    UserModule,
    BoxModule,
    RegistryModule,
    ScheduleModule.forRoot(),
    UsageModule,
    AnalyticsModule,
    OrganizationModule,
    RegionModule,
    AdminModule,
    EmailModule.forRootAsync({
      inject: [TypedConfigService],
      useFactory: (configService: TypedConfigService) => {
        return {
          host: configService.get('smtp.host'),
          port: configService.get('smtp.port'),
          user: configService.get('smtp.user'),
          password: configService.get('smtp.password'),
          secure: configService.get('smtp.secure'),
          from: configService.get('smtp.from'),
          dashboardUrl: configService.getOrThrow('dashboardUrl'),
        }
      },
    }),
    NotificationModule,
    WebhookModule,
    AuditModule,
    HealthModule,
    StatusSyncModule,
    ClickHouseModule,
    BoxliteRestModule,
    McpModule,
    OpenFeatureModule.forRoot({
      contextFactory: (request: ExecutionContext) => {
        const req = request.switchToHttp().getRequest()

        return {
          targetingKey: req.user?.userId,
          organizationId: req.user?.organizationId,
        }
      },
    }),
  ],
  controllers: [],
  providers: [AppService, DatabaseTelemetry, DatabasePoolWarmup, RedisConnectionManager],
})
export class AppModule implements NestModule {
  constructor(analytics: AnalyticsService) {
    OpenFeature.setProvider(
      new OpenFeaturePostHogProvider({
        apiKey: process.env.POSTHOG_API_KEY,
        clientOptions: { host: process.env.POSTHOG_HOST },
        reportExposure: (flag, value, userId, orgId) =>
          analytics.capture(
            {
              event: '$feature_flag_called',
              distinctId: userId,
              groups: orgId ? { organization: orgId } : undefined,
              properties: { $feature_flag: flag, $feature_flag_response: value },
            },
            { users: [userId], organizations: orgId ? [orgId] : [] },
          ),
      }),
    )
  }

  configure(consumer: MiddlewareConsumer) {
    consumer.apply(VersionHeaderMiddleware).forRoutes({ path: '{*path}', method: RequestMethod.ALL })
    consumer.apply(FailedAuthRateLimitMiddleware).forRoutes({ path: '{*path}', method: RequestMethod.ALL })
    consumer.apply(MaintenanceMiddleware).forRoutes({ path: '{*path}', method: RequestMethod.ALL })
  }
}
