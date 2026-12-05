/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, Logger } from '@nestjs/common'
import { Redis } from 'ioredis'
import { DataSource } from 'typeorm'
import {
  boxLookupCacheKeyByAuthToken,
  boxLookupCacheKeyById,
  boxLookupCacheKeyByName,
  boxOrgIdCacheKeyById,
  boxOrgIdCacheKeyByName,
} from '../utils/box-lookup-cache.util'

type InvalidateBoxLookupCacheArgs =
  | {
      id: string
      organizationId: string
      name: string
      previousOrganizationId?: string | null
      previousName?: string | null
    }
  | {
      authToken: string
    }

@Injectable()
export class BoxLookupCacheInvalidationService {
  private readonly logger = new Logger(BoxLookupCacheInvalidationService.name)

  constructor(
    private readonly dataSource: DataSource,
    @InjectRedis() private readonly redis: Redis,
  ) {}

  invalidate(args: InvalidateBoxLookupCacheArgs): void {
    if (!this.dataSource.queryResultCache) return

    if ('authToken' in args) {
      this.remove(
        [boxLookupCacheKeyByAuthToken({ authToken: args.authToken })],
        `Invalidated box lookup cache for authToken ${args.authToken}`,
        `Failed to invalidate box lookup cache for authToken ${args.authToken}`,
      )
      return
    }

    const cacheIds = this.boxCacheIds(args)
    if (cacheIds.length === 0) return
    this.remove(
      cacheIds,
      `Invalidated box lookup cache for ${args.id}`,
      `Failed to invalidate box lookup cache for ${args.id}`,
    )
  }

  invalidateOrgId(args: {
    id: string
    organizationId: string
    name: string
    previousOrganizationId?: string | null
    previousName?: string | null
  }): void {
    if (!this.dataSource.queryResultCache) return

    const cacheIds: string[] = []
    for (const organizationId of this.organizationIds(args)) {
      cacheIds.push(boxOrgIdCacheKeyById({ organizationId, id: args.id }))
      for (const boxName of this.names(args)) {
        cacheIds.push(boxOrgIdCacheKeyByName({ organizationId, boxName }))
      }
    }

    cacheIds.push(boxOrgIdCacheKeyById({ id: args.id }))
    for (const boxName of this.names(args)) cacheIds.push(boxOrgIdCacheKeyByName({ boxName }))
    this.remove(
      cacheIds,
      `Invalidated box orgId cache for ${args.id}`,
      `Failed to invalidate box orgId cache for ${args.id}`,
    )
  }

  private boxCacheIds(args: Exclude<InvalidateBoxLookupCacheArgs, { authToken: string }>): string[] {
    const cacheIds: string[] = []
    for (const organizationId of [...this.organizationIds(args), undefined]) {
      for (const returnDestroyed of [false, true]) {
        cacheIds.push(boxLookupCacheKeyById({ organizationId, returnDestroyed, id: args.id }))
        for (const boxName of this.names(args)) {
          cacheIds.push(boxLookupCacheKeyByName({ organizationId, returnDestroyed, boxName }))
        }
      }
    }
    return cacheIds
  }

  private organizationIds(args: {
    organizationId: string
    previousOrganizationId?: string | null
  }): string[] {
    return Array.from(
      new Set(
        [args.organizationId, args.previousOrganizationId].filter((id): id is string =>
          Boolean(id && id.trim().length > 0),
        ),
      ),
    )
  }

  private names(args: { name: string; previousName?: string | null }): string[] {
    return Array.from(new Set([args.name, args.previousName].filter((name): name is string => Boolean(name?.trim()))))
  }

  private remove(cacheIds: string[], successMessage: string, failureMessage: string): void {
    this.redis
      .del(...cacheIds.map((cacheId) => `typeorm:${cacheId}`))
      .then(() => this.logger.debug(successMessage))
      .catch((error) =>
        this.logger.warn(`${failureMessage}: ${error instanceof Error ? error.message : String(error)}`),
      )
  }
}
