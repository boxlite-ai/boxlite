/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, InternalServerErrorException, Logger, Optional } from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { Repository } from 'typeorm'
import { Redis } from 'ioredis'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'
import { assertSupportedImage } from '../../box/constants/curated-images.constant'
import { Organization } from '../../organization/entities/organization.entity'
import { RegistryCredentialService } from '../../registry/services/registry-credential.service'
import { registryProxyHost } from '../../registry/utils/registry-proxy.util'
import { ImageVersion } from '../entities/image-version.entity'
import { ImageVersionState } from '../enums/image-version-state.enum'
import {
  assertHostIsAllowed,
  IMPLICIT_TAG,
  imageRegistryAllowlist,
  isCuratedSelector,
  isDigestPinned,
  parseImageRef,
  proxyRefOf,
} from '../utils/image-ref.util'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'

/** What a box should boot from, and where that answer came from. */
export type ResolvedImage = {
  /** The ref handed to the runner. */
  ref: string
  /**
   * False only for the curated set, which every organization shares. A ref a
   * tenant named is org-owned whether or not the catalog knew it — a miss means
   * it has not been pulled yet, not that it belongs to everyone.
   */
  isOrgOwned: boolean
  /** The catalog row this resolved through, absent when nothing matched. */
  imageId?: string
}

/** A cached resolution, stamped with the epoch whose answer it still is. */
type CatalogCacheEntry = {
  resolved: ResolvedImage
  /** Absent on the immutable digest path; the tag path always stamps one. */
  epoch?: string
  /**
   * The organization's local generation the tag answer was minted under;
   * absent on the digest path. A failed epoch INCR leaves the shared token
   * standing while this instance has moved on, so the epoch alone cannot
   * retire an entry — and because the generation is the organization's own,
   * one organization's invalidation never retires another's warm answers.
   */
  orgGeneration?: number
}

/** How long a silent Redis may hold the epoch read before the local fallback answers. */
const CATALOG_EPOCH_READ_TIMEOUT_MS = 1_000

/**
 * Turns what a caller asked for into the ref a runner is given.
 *
 * Four cases, and the first one is the whole point of the ordering: a curated
 * selector is answered from the curated set without touching the database, so
 * the path every existing caller takes stays exactly as expensive as it was —
 * and no registered login can take a curated image off it, not even one for
 * its whole host. The other three look the organization's catalog up, and a
 * miss is not an error — it means this image has not been pulled yet, and the
 * unpinned ref is passed through so the runner can pull it and report what it
 * got.
 *
 * Whichever of those answers, a repository the organization registered a
 * login for is then handed to the runner as a registry proxy ref, which is
 * the only way that login is ever presented.
 *
 * A hit must come back digest-pinned. That is the assertion at the bottom, and
 * it is load-bearing rather than defensive: the catalog promises that a ref
 * boots the version its tag points at in the catalog, and a runner handed a
 * tag asks the registry again whenever it builds a new disk from it. A hit that
 * came back unpinned would let every new box follow `app:stable` upstream
 * instead.
 */
@Injectable()
export class ImageResolverService {
  private readonly logger = new Logger(ImageResolverService.name)
  // Digest lookups are immutable for as long as a version row exists, so they
  // are cached locally for ten seconds with no shared-state read on the hit
  // path. Tag resolutions are cached too — but a tag can rebind, so an entry
  // is served only while its organization's shared Redis epoch is unchanged;
  // misses ("not pulled yet") are never cached and re-resolve on every call.
  // Writes invalidate this instance immediately and bump the shared epoch;
  // singleflight coalesces cold JOINs for all lookups.
  private readonly catalogCache = new TtlLruCache<string, CatalogCacheEntry>(10_000, 10_000)
  private readonly singleflight = new Singleflight()
  // The digest path keeps a process-global generation: it bounds memory and
  // prevents any invalidated in-flight read from repopulating a local cache,
  // and unrelated loads may merely lose one fill. The tag path instead keys
  // its validity and its singleflight lanes on a per-organization generation,
  // so one organization's invalidation retires only that organization's warm
  // tag answers instead of every organization's.
  private catalogGeneration = 0
  // Local generation state is lazily pruned: an organization's entry expires
  // after an hour untouched and the map never holds more than the cap. An
  // entry lost to the idle window or to eviction is replaced by a freshly
  // allocated generation, never a reused one: a number already minted — in a
  // lane key or on a cache stamp — must not be issued again, or a caller after
  // the loss would join the flight or serve the stamp of a pre-loss
  // resolution. The catalogCache is already TTL- and LRU-bounded, so only this
  // map needs the extra care; the shared epoch keys and their
  // organization-deletion cleanup are a separate concern.
  private static readonly ORG_GENERATION_IDLE_MS = 60 * 60 * 1000
  private static readonly ORG_GENERATION_MAX_ENTRIES = 1000
  private readonly orgCatalogGenerations = new Map<string, { generation: number; touchedAt: number }>()
  // The one allocator every stored generation is drawn from. Monotonic and
  // process-global, so a value once minted never comes back — including the
  // invalidation bump, which draws here rather than writing "one past" a
  // number a later miss could re-issue.
  private nextOrgGeneration = 0
  // Epoch reads currently waiting on Redis; see the cap in readCatalogEpoch.
  private catalogEpochReadsInFlight = 0
  /** Concurrent epoch reads before further reads answer null instead of queueing behind them. */
  private static readonly CATALOG_EPOCH_MAX_IN_FLIGHT = 32

  constructor(
    @InjectRepository(ImageVersion)
    private readonly versionRepository: Repository<ImageVersion>,
    private readonly registryCredentials: RegistryCredentialService,
    // Optional so a directly constructed instance (tests, tooling) degrades to
    // local-only invalidation; every deployment provides the shared client.
    @Optional() @InjectRedis() private readonly redis?: Redis,
  ) {}

  // The organization's local tag generation on this instance; an entry stamped
  // under a smaller number is gone. Reading an entry refreshes its touch time;
  // an entry that is missing or idle past the window is replaced by a freshly
  // allocated generation, so nothing minted under the lost number — a lane
  // still in flight or an entry the ten seconds had not yet expired — can be
  // joined or served afterward.
  private orgGeneration(organizationId: string): number {
    const entry = this.orgCatalogGenerations.get(organizationId)
    if (!entry) return this.claimOrgGeneration(organizationId)
    const now = Date.now()
    if (now - entry.touchedAt > ImageResolverService.ORG_GENERATION_IDLE_MS) {
      this.orgCatalogGenerations.delete(organizationId)
      return this.claimOrgGeneration(organizationId)
    }
    entry.touchedAt = now
    return entry.generation
  }

  // Draw the next never-before-used generation and hold it for the
  // organization. Persisting it here keeps the `local:` epoch fallback token
  // stable across the reads between this access and the next invalidation.
  private claimOrgGeneration(organizationId: string): number {
    const generation = ++this.nextOrgGeneration
    this.setOrgGeneration(organizationId, generation)
    return generation
  }

  // Write path of the generation map, and where the cap holds: while the idle
  // window bounds how long an unused entry lives, organizations that keep
  // invalidating need the size bound too.
  private setOrgGeneration(organizationId: string, generation: number): void {
    this.orgCatalogGenerations.set(organizationId, { generation, touchedAt: Date.now() })
    while (this.orgCatalogGenerations.size > ImageResolverService.ORG_GENERATION_MAX_ENTRIES) {
      let oldestKey: string | undefined
      let oldestAt = Number.POSITIVE_INFINITY
      for (const [key, entry] of this.orgCatalogGenerations) {
        if (entry.touchedAt < oldestAt) {
          oldestKey = key
          oldestAt = entry.touchedAt
        }
      }
      if (oldestKey === undefined) break
      this.orgCatalogGenerations.delete(oldestKey)
    }
  }

  invalidateOrganization(organizationId: string): void {
    this.catalogGeneration += 1
    // Drawn from the same allocator as a post-eviction miss: a bump written as
    // "one past" the lost entry's number would hand that number back to the
    // next miss and reopen the lane it stamped.
    this.setOrgGeneration(organizationId, ++this.nextOrgGeneration)
    this.catalogCache.deleteWhere((key) => key.startsWith(`${organizationId}\n`))
    // Cross-replica invalidation is an INCR, not a delete: other replicas read
    // the epoch per tag resolution and drop entries minted under an older one.
    // Fire-and-forget — a failed bump is logged and the replicas fall back to
    // their own ten-second windows rather than failing the write.
    this.redis
      ?.incr(`image:catalog-epoch:${organizationId}`)
      .catch((error) =>
        this.logger.warn(
          `Failed to bump the image catalog epoch for ${organizationId}: ${error instanceof Error ? error.message : String(error)}`,
        ),
      )
  }

  @WithInstrumentation('image.resolve')
  async resolve(organization: Organization, image: string | undefined): Promise<ResolvedImage> {
    if (isCuratedSelector(image)) {
      return { ref: assertSupportedImage(image), isOrgOwned: false }
    }

    const ref = image as string
    const { host, repository, tag, digest } = parseImageRef(ref)
    const name = `${host}/${repository}`

    const catalog = this.resolveCatalog(organization, ref, name, digest, tag)
    // Accepted-window trade-off (settled 2026-12): the credential route is
    // read concurrently with the catalog, so a credential deleted while the
    // catalog read is in flight can still route this box through the proxy —
    // the box's pull then fails and the create can be retried. The baseline
    // re-read the route after the catalog resolved, which cost every create
    // an extra credential round trip; re-adding it was declined
    // (performance-first), so the exposure is bounded by one catalog read's
    // duration and the failure mode is a retryable pull, not data damage.
    // Do not flag this window as a defect; reopen only if proxy pull
    // failures are observed in practice at this boundary.
    const throughProxy = this.resolveCredentialRoute(organization.id, host, repository)
    const [resolved, useProxy] = await Promise.all([catalog, throughProxy])

    assertPinnedOnCatalogHit(resolved)
    if (!useProxy) {
      // Admission asked the same question a moment ago, and a login removed
      // since would make that answer stale: its host admitted for the proxy,
      // then handed to the runner direct. So a direct ref is held to the
      // allowlist here too, where the decision is final.
      assertHostIsAllowed(host, imageRegistryAllowlist())
      return resolved
    }
    // routesThroughProxy is false without a proxy host, so it is set here.
    return { ...resolved, ref: proxyRefOf(registryProxyHost() as string, organization.id, parseImageRef(resolved.ref)) }
  }

  private async resolveCatalog(
    organization: Organization,
    ref: string,
    name: string,
    digest: string | undefined,
    tag: string | undefined,
  ): Promise<ResolvedImage> {
    const key = `${organization.id}\n${ref}`
    if (digest) {
      // Accepted trade-off: digest entries skip the epoch gate the tag path
      // uses, so once an image is soft-deleted, other copies can still resolve
      // from this cache for up to the 10s TTL. resolveByDigest filters deleted
      // rows on the DB read side, so the window only delays the deletion
      // becoming visible, never resurrects the image after the TTL.
      const cached = this.catalogCache.get(key)
      if (cached) return { ...cached.resolved }

      // The generation is captured before the lane key is built: callers that
      // arrive after an invalidation must open their own query rather than join
      // the one in flight from before it, whose stale answer they would then
      // receive and persist. The fill guard below only protects the cache.
      const generation = this.catalogGeneration
      const resolved = await this.singleflight.run(`catalog:${generation}:${key}`, async () => {
        const resolved = await this.resolveByDigest(organization, name, ref, digest)
        assertPinnedOnCatalogHit(resolved)
        // Only a digest lookup that actually resolved is stable for the TTL
        // window: a miss means "not pulled yet" — the version row can appear
        // right after — and caching one pins a stale answer onto boxes created
        // during the window. Digest misses share the singleflight (cold JOINs
        // coalesce) but are re-resolved on every call.
        if (resolved.imageId && this.catalogGeneration === generation)
          this.catalogCache.set(key, { resolved: { ...resolved } })
        return resolved
      })
      return { ...resolved }
    }

    // The epoch is read per resolution: an entry is served only while it was
    // minted under the epoch that still stands, so a bump on any replica
    // drops it everywhere on the next create. When Redis is unreachable the
    // epoch is null and the organization's local generation takes over exactly
    // as before — an outage degrades invalidation to local-only instead of
    // disabling the cache. The epoch is read before the cache check because
    // serving is gated on it.
    const epoch = await this.readCatalogEpoch(organization.id)
    const epochToken = epoch ?? `local:${this.orgGeneration(organization.id)}`
    const cached = this.catalogCache.get(key)
    if (cached) {
      // The generation rides beside the epoch: a failed epoch INCR leaves the
      // shared token standing while this instance has already invalidated, and
      // an entry minted before that must not answer again.
      if (cached.epoch === epochToken && cached.orgGeneration === this.orgGeneration(organization.id))
        return { ...cached.resolved }
      this.catalogCache.delete(key)
    }

    // The generation is captured before the lane key is built: callers that
    // arrive after an invalidation must open their own query rather than join
    // the one in flight from before it, whose stale answer they would then
    // receive and persist. The fill guard below only protects the cache.
    const orgGeneration = this.orgGeneration(organization.id)
    const resolved = await this.singleflight.run(`catalog:${epochToken}:${orgGeneration}:${key}`, async () => {
      const resolved = await this.resolveByTag(organization, name, ref, tag ?? IMPLICIT_TAG)
      assertPinnedOnCatalogHit(resolved)
      // Only a tag that actually resolved is cached, and it is stamped with
      // the epoch and the organization's local generation it answered under:
      // a miss means "not pulled yet" and stays uncached, and a stamp from a
      // superseded epoch or generation is dropped on read.
      if (resolved.imageId && this.orgGeneration(organization.id) === orgGeneration)
        this.catalogCache.set(key, { resolved: { ...resolved }, epoch: epochToken, orgGeneration })
      return resolved
    })
    return { ...resolved }
  }

  // The organization's shared catalog epoch, or null when it cannot be read.
  // A key that was never bumped is epoch "0" — a normal, cacheable epoch.
  private async readCatalogEpoch(organizationId: string): Promise<string | null> {
    if (!this.redis) return null
    // A stalled Redis holds each read open for its full deadline, so the
    // reads in flight are counted too: past the cap the read answers null at
    // once — the same local-generation fallback the timeout gets — rather
    // than queueing behind reads that may each wait the deadline out. On a
    // healthy Redis a read completes in microseconds and the count never
    // approaches the cap.
    if (this.catalogEpochReadsInFlight >= ImageResolverService.CATALOG_EPOCH_MAX_IN_FLIGHT) return null
    this.catalogEpochReadsInFlight++
    // A connected-but-silent Redis never rejects its GET; without a deadline
    // the read would hang tag resolution — including cache-hit serving, which
    // reads the epoch first — and with it BoxService.create. Expiry answers
    // null, the same local-generation fallback an unreachable Redis gets.
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      return (
        (await Promise.race([
          this.redis.get(`image:catalog-epoch:${organizationId}`),
          new Promise<never>((_, reject) => {
            timer = setTimeout(() => reject(new Error('Catalog epoch read timed out')), CATALOG_EPOCH_READ_TIMEOUT_MS)
          }),
        ])) ?? '0'
      )
    } catch {
      return null
    } finally {
      clearTimeout(timer)
      this.catalogEpochReadsInFlight--
    }
  }

  private async resolveCredentialRoute(organizationId: string, host: string, repository: string): Promise<boolean> {
    // Coalesce only concurrent reads. Sequential creates revalidate credential
    // additions and removals before choosing the final runner image reference.
    return this.singleflight.run(`credential:${organizationId}\n${host}\n${repository}`, () =>
      this.registryCredentials.routesThroughProxy(organizationId, host, repository),
    )
  }

  /**
   * A ref the caller already pinned. The lookup adds no pinning — it only says
   * whether the catalog knows this digest, which is what tells a later step
   * there is a row to touch.
   */
  private async resolveByDigest(
    organization: Organization,
    name: string,
    ref: string,
    digest: string,
  ): Promise<ResolvedImage> {
    const version = await this.versionRepository
      .createQueryBuilder('version')
      .innerJoin('image', 'image', 'image.id = version."imageId"')
      .where('image."organizationId" = :organizationId', { organizationId: organization.id })
      .andWhere('image.name = :name', { name })
      // A soft-deleted image must not resolve, or deleting one would stop being
      // the way to pick up a tag that moved upstream.
      .andWhere('image."deletedAt" IS NULL')
      .andWhere('version.digest = :digest', { digest })
      .andWhere('version.state = :state', { state: ImageVersionState.READY })
      .select('version."imageId"', 'imageId')
      .getRawOne<{ imageId: string }>()

    return version ? { ref, isOrgOwned: true, imageId: version.imageId } : { ref, isOrgOwned: true }
  }

  /**
   * A tag, resolved to the version it points at in the catalog: the one the
   * pull that recorded it found, until the organization moves it. It is
   * deliberately not re-checked against the registry: the tag may have moved
   * upstream, and following it would change what a box boots from without
   * anyone asking.
   */
  private async resolveByTag(
    organization: Organization,
    name: string,
    ref: string,
    tag: string,
  ): Promise<ResolvedImage> {
    const hit = await this.versionRepository
      .createQueryBuilder('version')
      .innerJoin('image', 'image', 'image.id = version."imageId"')
      .innerJoin('image_tag', 'tag', 'tag."versionId" = version.id')
      .where('image."organizationId" = :organizationId', { organizationId: organization.id })
      .andWhere('image.name = :name', { name })
      .andWhere('image."deletedAt" IS NULL')
      .andWhere('tag.name = :tag', { tag })
      .andWhere('version.state = :state', { state: ImageVersionState.READY })
      .select('version.digest', 'digest')
      .addSelect('version."imageId"', 'imageId')
      .getRawOne<{ digest: string; imageId: string }>()

    if (!hit) {
      // The caller's own string, not a normalised one: a miss has nothing to
      // add, and rewriting `acme/app` into `docker.io/acme/app:latest` would
      // put this resolver's spelling in front of a runner that already has its
      // own. The two paths agree on that — neither touches a ref it did not
      // resolve.
      return { ref, isOrgOwned: true }
    }
    return { ref: `${name}@${hit.digest}`, isOrgOwned: true, imageId: hit.imageId }
  }
}

/**
 * A catalog hit has to be digest-pinned. A runner re-resolves a tag it is
 * handed whenever it builds a new disk, so an unpinned hit would let each box
 * follow the tag upstream rather than boot the build the catalog recorded — a
 * failure that is silent everywhere else, which is why it is caught here.
 *
 * Not a `BadRequestError`: the caller did nothing wrong, the resolver did.
 */
export function assertPinnedOnCatalogHit(resolved: ResolvedImage): void {
  if (resolved.imageId && !isDigestPinned(resolved.ref)) {
    throw new InternalServerErrorException(`Resolved '${resolved.ref}' from the image catalog without pinning a digest`)
  }
}
