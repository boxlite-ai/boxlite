/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Module, NestModule, MiddlewareConsumer, RequestMethod, ExecutionContext } from '@nestjs/common'
import { VersionHeaderMiddleware } from './common/middleware/version-header.middleware'
import { FailedAuthRateLimitMiddleware } from './common/middleware/failed-auth-rate-limit.middleware'
import { AppService } from './app.service'
import { DatabaseTelemetry } from './common/utils/database-telemetry'
import { UserModule } from './user/user.module'
import { TypeOrmModule } from '@nestjs/typeorm'
import { DataSource } from 'typeorm'
import type { PostgresDriver } from 'typeorm/driver/postgres/PostgresDriver'
import { namePostgresInPoolFailures } from './exceptions/dependency-outage.exception'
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
      useFactory: (configService: TypedConfigService) => {
        return {
          type: 'postgres',
          host: configService.getOrThrow('database.host'),
          port: configService.getOrThrow('database.port'),
          username: configService.getOrThrow('database.username'),
          password: configService.getOrThrow('database.password'),
          database: configService.getOrThrow('database.database'),
          autoLoadEntities: true,
          migrations: [join(__dirname, 'migrations/**/*-migration.{ts,js}')],
          migrationsTransactionMode: 'each',
          migrationsRun: configService.get('runMigrations') || !configService.getOrThrow('production'),
          namingStrategy: new CustomNamingStrategy(),
          manualInitialization: configService.get('skipConnections'),
          ssl: configService.get('database.tls.enabled')
            ? {
                rejectUnauthorized: configService.get('database.tls.rejectUnauthorized'),
              }
            : undefined,
          extra: {
            max: configService.get('database.pool.max'),
            min: configService.get('database.pool.min'),
            idleTimeoutMillis: configService.get('database.pool.idleTimeoutMillis'),
            connectionTimeoutMillis: configService.get('database.pool.connectionTimeoutMillis'),
          },
          cache: {
            type: 'ioredis',
            ignoreErrors: true,
            options: configService.getRedisConfig({ keyPrefix: 'typeorm:' }),
          },
          entitySkipConstructor: true,
        }
      },
      // A connection the pool fails to make is a bare socket error, which does not say which
      // dependency was down; naming Postgres on it lets every caller answer `database_error`.
      // The pools exist only once Nest has initialized the data source, which it skips when
      // connections are.
      dataSourceFactory: async (options) => {
        const dataSource = new DataSource(options!)
        const initialize = dataSource.initialize.bind(dataSource)
        dataSource.initialize = async () => {
          const started = await initialize()
          const { master, slaves } = started.driver as PostgresDriver
          for (const pool of [master, ...slaves]) namePostgresInPoolFailures(pool)
          return started
        }
        return dataSource
      },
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
      exclude: ['/api/{*path}'],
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
        options: configService.getRedisConfig(),
      }),
    }),
    RedisModule.forRootAsync(
      {
        inject: [TypedConfigService],
        useFactory: (configService: TypedConfigService) => ({
          type: 'single',
          options: configService.getRedisConfig({ db: 1 }),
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
  providers: [AppService, DatabaseTelemetry],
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
