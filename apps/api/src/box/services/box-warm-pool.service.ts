/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Inject, Injectable, InternalServerErrorException, Logger } from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { Cron, CronExpression } from '@nestjs/schedule'
import { In, MoreThan, Not, Raw, Repository } from 'typeorm'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { BoxRepository } from '../repositories/box.repository'
import { Box } from '../entities/box.entity'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { WarmPool } from '../entities/warm-pool.entity'
import { EventEmitter2, OnEvent } from '@nestjs/event-emitter'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxOrganizationUpdatedEvent } from '../events/box-organization-updated.event'
import { ConfigService } from '@nestjs/config'
import { BoxClass } from '../enums/box-class.enum'
import { BoxState } from '../enums/box-state.enum'
import { Runner } from '../entities/runner.entity'
import { WarmPoolTopUpRequested } from '../events/warmpool-topup-requested.event'
import { WarmPoolEvents } from '../constants/warmpool-events.constants'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import {
  warmPoolBoxWhere,
  warmPoolRowWhere,
  warmPoolSpecOfBox,
  warmPoolSpecOfRow,
  WarmPoolSpec,
} from '../utils/warm-pool-match.util'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'

import { EXTENDED_OUTBOUND, DUAL_STACK, needsIPv6 } from '../utils/extended-outbound'
import { NETWORK_RATE_LIMIT_CAPABILITY } from '../utils/network-rate-limit.util'
import type { EffectiveNetworkRateLimit } from './per-box-limits'

export type FetchWarmPoolBoxParams = {
  outbound?: { outboundAllowNet?: string[] | null; outboundDenyNet?: string[] | null }
  /** The policy the claiming request resolved. A pool Box shaped differently is not offered. */
  networkRateLimit?: EffectiveNetworkRateLimit
  image: string
  target: string
  class: BoxClass
  cpu: number
  mem: number
  disk: number
  gpu: number
  osUser: string
  env: { [key: string]: string }
  organizationId: string
  state: string
}

@Injectable()
export class BoxWarmPoolService {
  private readonly logger = new Logger(BoxWarmPoolService.name)

  constructor(
    @InjectRepository(WarmPool)
    private readonly warmPoolRepository: Repository<WarmPool>,
    private readonly boxRepository: BoxRepository,
    @InjectRepository(Runner)
    private readonly runnerRepository: Repository<Runner>,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly configService: ConfigService,
    @Inject(EventEmitter2)
    private eventEmitter: EventEmitter2,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  private getRequiredConfig<T>(key: string): T {
    try {
      return this.configService.getOrThrow<T>(key)
    } catch (cause) {
      throw new InternalServerErrorException(
        { message: 'Warm pool configuration is incomplete', code: 'config_error' },
        { cause },
      )
    }
  }

  //  on init
  async onApplicationBootstrap() {
    //  await this.adHocBackupCheck()
  }

  @WithInstrumentation('box.warm_pool_fetch')
  async fetchWarmPoolBox(params: FetchWarmPoolBoxParams): Promise<Box | null> {
    // Existing pool specifications are integer GiB; a fractional request must
    // neither claim a larger Box nor poison the shared image miss cache.
    if (!Number.isInteger(params.mem)) return null
    //  check if box is warm pool
    const warmPoolItem = await this.warmPoolRepository.findOne({
      where: { ...warmPoolRowWhere(params), pool: MoreThan(0) },
    })
    if (warmPoolItem) {
      const availabilityScoreThreshold = this.getRequiredConfig<number>('runnerScore.thresholds.availability')

      // Build subquery to find excluded runners (draining, unschedulable or low score)
      const excludedRunnersSubquery = this.runnerRepository
        .createQueryBuilder('runner')
        .select('runner.id')
        .where('runner.region = :region')
        .andWhere(
          '(runner.draining = true OR runner.unschedulable = true OR runner.availabilityScore < :scoreThreshold)',
        )

      const spec = warmPoolSpecOfRow(warmPoolItem)
      const queryBuilder = this.boxRepository
        .createQueryBuilder('box')
        .where('box.organizationId = :organizationId', {
          organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        })
        .andWhere('box.state = :state', { state: BoxState.STARTED })
        // Cleanup tombstones a pool Box in place — pending=true,
        // desiredState=destroyed — and the destroy takes a moment to finish;
        // such a row must not be handed out, or the claim resurrects a box
        // that is being torn down.
        .andWhere('box.pending = false')
        .andWhere('box."desiredState" = :desiredState', { desiredState: BoxDesiredState.STARTED })
        .andWhere(`box.runnerId NOT IN (${excludedRunnersSubquery.getQuery()})`)
        // The subquery reads `:region` too, and it names that parameter rather
        // than building it from the tuple. The loop below binds it as well —
        // to the same value, since both come from `spec` — but binding it here
        // is what keeps renaming a tuple field from breaking the exclusion at
        // runtime and nowhere else. Neither binding is redundant on its own.
        .setParameters({ region: spec.target, scoreThreshold: availabilityScoreThreshold })
      // The tuple, one column per entry, from the same place the pool row was
      // found with. A query builder is needed here for the runner-exclusion
      // subquery, which a find-options where cannot express.
      for (const [column, value] of Object.entries(warmPoolBoxWhere(spec))) {
        queryBuilder.andWhere(`box.${column} = :${column}`, { [column]: value })
      }

      // Match the whole policy before sampling. A partially spent burst stays with the warm Box.
      const caps: string[] = []
      if (params.networkRateLimit) {
        queryBuilder.andWhere(`box."networkRateLimit" -> 'effective' = :policy::jsonb`, {
          policy: JSON.stringify(params.networkRateLimit),
        })
        caps.push(NETWORK_RATE_LIMIT_CAPABILITY)
      } else {
        queryBuilder.andWhere('box."networkRateLimit" IS NULL')
      }
      if (params.outbound) {
        caps.push(EXTENDED_OUTBOUND)
        if (needsIPv6(params.outbound)) caps.push(DUAL_STACK)
      }
      if (caps.length) {
        const capable = this.runnerRepository
          .createQueryBuilder('source')
          .select('source.id')
          .where('source.apiVersion = :version')
          .andWhere('source.capabilities @> :caps')
        queryBuilder.andWhere(`box.runnerId IN (${capable.getQuery()})`, { version: '2', caps: JSON.stringify(caps) })
      }

      const candidateLimit = this.getRequiredConfig<number>('warmPool.candidateLimit')
      const warmPoolBoxes = await queryBuilder.orderBy('RANDOM()').take(candidateLimit).getMany()

      //  make sure we only release warm pool box once
      let warmPoolBox: Box | null = null
      for (const box of warmPoolBoxes) {
        const lockKey = `box-warm-pool-${box.id}`
        if (!(await this.redisLockProvider.lock(lockKey, 10))) {
          continue
        }

        warmPoolBox = box
        break
      }

      return warmPoolBox
    }

    //  no warm pool config exists for this image — cache it so callers can skip
    await this.redis.set(`warm-pool:skip:${params.image}`, '1', 'EX', 60)

    return null
  }

  /**
   * How many boxes a pool row currently has. Errored boxes do not count — the
   * pool is short by one until they are cleaned up, which is what makes the
   * top-up fire again.
   */
  private countPoolBoxes(spec: WarmPoolSpec): Promise<number> {
    return this.boxRepository.count({
      where: {
        ...warmPoolBoxWhere(spec),
        runnerId: Raw((column) => `${column} IN (SELECT id FROM runner WHERE NOT draining AND NOT unschedulable)`),
        organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
        desiredState: BoxDesiredState.STARTED,
        state: Not(In([BoxState.ERROR])),
      },
    })
  }

  //  todo: make frequency configurable or more efficient
  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'warm-pool-check' })
  @LogExecution('warm-pool-check')
  @WithInstrumentation()
  async warmPoolCheck(): Promise<void> {
    const warmPoolItems = await this.warmPoolRepository.find()

    await Promise.all(
      warmPoolItems.map(async (warmPoolItem) => {
        const lockKey = `warm-pool-lock-${warmPoolItem.id}`
        if (!(await this.redisLockProvider.lock(lockKey, 720))) {
          return
        }

        const boxCount = await this.countPoolBoxes(warmPoolSpecOfRow(warmPoolItem))

        const missingCount = warmPoolItem.pool - boxCount
        if (missingCount > 0) {
          const promises = []
          this.logger.debug(`Creating ${missingCount} boxes for warm pool id ${warmPoolItem.id}`)

          for (let i = 0; i < missingCount; i++) {
            promises.push(
              this.eventEmitter.emitAsync(WarmPoolEvents.TOPUP_REQUESTED, new WarmPoolTopUpRequested(warmPoolItem)),
            )
          }

          // Wait for all promises to settle before releasing the lock. Otherwise, another worker could start creating boxes
          await Promise.allSettled(promises)
        }

        await this.redisLockProvider.unlock(lockKey)
      }),
    )
  }

  @OnEvent(BoxEvents.ORGANIZATION_UPDATED)
  async handleBoxOrganizationUpdated(event: BoxOrganizationUpdatedEvent) {
    if (event.newOrganizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
      return
    }
    const spec = warmPoolSpecOfBox(event.box)
    if (!Number.isInteger(spec.mem)) return
    const warmPoolItem = await this.warmPoolRepository.findOne({
      where: warmPoolRowWhere(spec),
    })

    if (!warmPoolItem) {
      return
    }

    const boxCount = await this.countPoolBoxes(warmPoolSpecOfRow(warmPoolItem))

    if (warmPoolItem.pool <= boxCount) {
      return
    }

    if (warmPoolItem) {
      this.eventEmitter.emit(WarmPoolEvents.TOPUP_REQUESTED, new WarmPoolTopUpRequested(warmPoolItem))
    }
  }
}
