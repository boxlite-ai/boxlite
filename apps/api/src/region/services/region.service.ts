/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */
import {
  Injectable,
  NotFoundException,
  ConflictException,
  BadRequestException,
  HttpException,
  HttpStatus,
} from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { DataSource, In, IsNull, Repository } from 'typeorm'
import { Logger } from '@nestjs/common'
import { REGION_NAME_REGEX } from '../constants/region-name-regex.constant'
import { CreateRegionInternalDto } from '../dto/create-region-internal.dto'
import { Region } from '../entities/region.entity'
import { Runner } from '../../box/entities/runner.entity'
import { RegionType } from '../enums/region-type.enum'
import { CreateRegionResponseDto } from '../dto/create-region.dto'
import { generateApiKeyHash, generateApiKeyValue } from '../../common/utils/api-key'
import { TypedConfigService } from '../../config/typed-config.service'
import { RegionDto } from '../dto/region.dto'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { RegionEvents } from '../constants/region-events.constant'
import { RegionCreatedEvent } from '../events/region-created.event'
import { RegionDeletedEvent } from '../events/region-deleted.event'
import { UpdateRegionDto } from '../dto/update-region.dto'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { isEnableApiModuleCache } from '../../common/utils/api-module-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'
import { copyEntity } from '../../common/utils/entity-copy.util'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'

@Injectable()
export class RegionService {
  private readonly lookupSingleflight = new Singleflight('region.lookup_sf_wait')
  // Region topology changes are rare. Writes invalidate this instance; other
  // replicas may serve a changed Region for up to five minutes.
  private readonly localRegionCache = new TtlLruCache<string, Region>(1_000, 5 * 60_000)
  private readonly logger = new Logger(RegionService.name)

  constructor(
    @InjectRepository(Region)
    private readonly regionRepository: Repository<Region>,
    @InjectRepository(Runner)
    private readonly runnerRepository: Repository<Runner>,
    private readonly dataSource: DataSource,
    private readonly eventEmitter: EventEmitter2,
    private readonly configService: TypedConfigService,
  ) {}

  /**
   * @param createRegionDto - The region details.
   * @param organizationId - The ID of the organization, or null for regions not associated with an organization.
   * @throws {BadRequestException} If the region name is invalid.
   * @throws {ConflictException} If the region with the same ID already exists or region with the same name already exists in the organization.
   */
  async create(
    createRegionDto: CreateRegionInternalDto,
    organizationId: string | null,
  ): Promise<CreateRegionResponseDto> {
    if (!REGION_NAME_REGEX.test(createRegionDto.name)) {
      throw new BadRequestException('Region name must contain only letters, numbers, underscores, periods, and hyphens')
    }
    if (createRegionDto.name.length < 2 || createRegionDto.name.length > 255) {
      throw new BadRequestException('Region name must be between 3 and 255 characters')
    }

    if (createRegionDto.id) {
      const existingRegion = await this.findOne(createRegionDto.id)
      if (existingRegion) {
        throw new ConflictException(`Region with id ${createRegionDto.id} already exists`)
      }
    }

    try {
      const proxyApiKey = createRegionDto.proxyUrl
        ? generateApiKeyValue(this.configService.getOrThrow('apiKey.prefix'), 'svc')
        : undefined

      const region = new Region({
        name: createRegionDto.name,
        enforceQuotas: createRegionDto.enforceQuotas,
        regionType: createRegionDto.regionType,
        id: createRegionDto.id,
        organizationId,
        proxyUrl: createRegionDto.proxyUrl,
        proxyApiKeyHash: proxyApiKey ? generateApiKeyHash(proxyApiKey) : null,
      })

      await this.dataSource.transaction(async (em) => {
        await em.save(region)
        await this.eventEmitter.emitAsync(RegionEvents.CREATED, new RegionCreatedEvent(em, region, organizationId))
      })
      // A miss for the new id may sit in the shared query cache (findOne caches
      // empty results too); retire it so the first read after create sees the
      // row immediately.
      await this.invalidateRegionQueryCache(region.id)

      return new CreateRegionResponseDto({
        id: region.id,
        proxyApiKey,
      })
    } catch (error) {
      if (error.code === '23505') {
        throw new ConflictException(`Region with name ${createRegionDto.name} already exists`)
      }
      throw error
    }
  }

  /**
   * @param id - The ID of the region.
   * @returns The region if found, or null otherwise.
   */
  @WithInstrumentation('region.lookup')
  async findOne(id: string, cache?: boolean): Promise<Region | null> {
    const cacheEnabled = cache ?? isEnableApiModuleCache(this.configService.get('apiModuleCache.enabled'))
    if (!cacheEnabled) return this.regionRepository.findOne({ where: { id } })

    const milliseconds = cache === true ? 30000 : 60000
    const cacheKey = `region:${cache === true ? '30s' : '60s'}:${id}`
    const local = this.localRegionCache.get(cacheKey)
    if (local) return copyEntity(local)
    const region = await this.lookupSingleflight.run(cacheKey, () =>
      this.regionRepository.findOne({
        where: { id },
        cache: { id: cacheKey, milliseconds },
      }),
    )
    if (region) this.localRegionCache.set(cacheKey, region)
    return region ? copyEntity(region) : null
  }

  /**
   * @param name - The name of the region.
   * @param organizationId - The organization ID, or null for regions not associated with an organization.
   * @returns The region if found, or null otherwise.
   */
  async findOneByName(name: string, organizationId: string | null): Promise<Region | null> {
    return await this.regionRepository.findOne({
      where: [{ name, organizationId: organizationId ?? IsNull() }],
    })
  }

  /**
   * @param proxyApiKey - The proxy API key.
   * @returns The region if found, or null otherwise.
   */
  async findOneByProxyApiKey(proxyApiKey: string): Promise<Region | null> {
    return await this.regionRepository.findOne({
      where: { proxyApiKeyHash: generateApiKeyHash(proxyApiKey) },
    })
  }

  /**
   * @param regionId - The ID of the region.
   * @returns The organization ID or null for for regions not associated with an organization if the region is found, or undefined if the region is not found.
   */
  async getOrganizationId(regionId: string): Promise<string | null | undefined> {
    const region = await this.regionRepository.findOne({
      where: {
        id: regionId,
      },
      select: ['organizationId'],
      loadEagerRelations: false,
    })

    if (!region) {
      return undefined
    }

    return region.organizationId ?? null
  }

  /**
   * @param organizationId - The organization ID of the regions to find.
   * @param regionType - If provided, only return regions of the specified type.
   * @returns The regions found ordered by name ascending.
   */
  async findAllByOrganization(organizationId: string, regionType?: RegionType): Promise<Region[]> {
    return this.regionRepository.find({
      where: {
        organizationId,
        ...(regionType ? { regionType } : {}),
      },
      order: {
        name: 'ASC',
      },
    })
  }

  /**
   * @param type - The type of the regions to find.
   * @returns The regions found ordered by name ascending.
   */
  async findAllByRegionType(regionType: RegionType): Promise<RegionDto[]> {
    const regions = await this.regionRepository.find({
      where: {
        regionType,
      },
      order: {
        name: 'ASC',
      },
    })

    return regions.map(RegionDto.fromRegion)
  }

  /**
   * @param ids - The IDs of the regions to find.
   * @returns The regions found.
   */
  async findByIds(ids: string[]): Promise<Region[]> {
    if (ids.length === 0) {
      return []
    }

    return this.regionRepository.find({
      where: {
        id: In(ids),
      },
    })
  }

  /**
   * @param id - The ID of the region to delete.
   * @throws {NotFoundException} If the region is not found.
   */
  async delete(id: string): Promise<void> {
    const region = await this.findOne(id)

    if (!region) {
      throw new NotFoundException('Region not found')
    }

    const runnerCount = await this.runnerRepository.count({
      where: {
        region: id,
      },
    })

    if (runnerCount > 0) {
      throw new HttpException(
        'Cannot delete region which has runners associated with it',
        HttpStatus.PRECONDITION_REQUIRED,
      )
    }

    await this.dataSource.transaction(async (em) => {
      await this.eventEmitter.emitAsync(RegionEvents.DELETED, new RegionDeletedEvent(em, region))
      await em.remove(region)
    })
    await this.invalidateRegionQueryCache(id)
    this.localRegionCache.deleteWhere((key) => key.endsWith(`:${id}`))
  }

  async update(regionId: string, updateRegion: UpdateRegionDto): Promise<void> {
    // Cache-off load: a 60s-stale copy (say, one carrying a proxyApiKeyHash a
    // replica already rotated) must not be saved back over the fresh row.
    const region = await this.findOne(regionId, false)

    if (!region) {
      throw new NotFoundException('Region not found')
    }

    await this.dataSource.transaction(async (em) => {
      if (updateRegion.proxyUrl !== undefined) {
        region.proxyUrl = updateRegion.proxyUrl ?? null
      }

      await em.save(region)
    })
    await this.invalidateRegionQueryCache(regionId)
    this.localRegionCache.deleteWhere((key) => key.endsWith(`:${regionId}`))
  }

  /**
   * @param regionId - The ID of the region.
   * @throws {NotFoundException} If the region is not found.
   * @throws {BadRequestException} If the region does not have a proxy URL configured.
   * @returns The newly generated proxy API key.
   */
  async regenerateProxyApiKey(regionId: string): Promise<string> {
    // Cache-off load: a stale copy's old proxyApiKeyHash would be saved back
    // over the rotated one, resurrecting a key a replica already replaced.
    const region = await this.findOne(regionId, false)

    if (!region) {
      throw new NotFoundException('Region not found')
    }

    if (!region.proxyUrl) {
      throw new BadRequestException('Region does not have a proxy URL configured')
    }

    const newApiKey = generateApiKeyValue(this.configService.getOrThrow('apiKey.prefix'), 'svc')
    region.proxyApiKeyHash = generateApiKeyHash(newApiKey)

    await this.regionRepository.save(region)
    await this.invalidateRegionQueryCache(regionId)
    this.localRegionCache.deleteWhere((key) => key.endsWith(`:${regionId}`))

    return newApiKey
  }

  // The findOne cache ids land in the shared TypeORM query cache (Redis-backed
  // in app.module), so a write must retire both policy variants: otherwise the
  // next findOne — including on this instance — answers from a stale shared
  // entry and refills the local layer with it.
  private async invalidateRegionQueryCache(regionId: string): Promise<void> {
    try {
      await this.dataSource.queryResultCache?.remove([`region:30s:${regionId}`, `region:60s:${regionId}`])
    } catch (error) {
      this.logger.warn(`Could not invalidate the shared query cache for region ${regionId}: ${error}`)
    }
  }
}
