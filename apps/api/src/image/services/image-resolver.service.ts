/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, InternalServerErrorException, Logger, Optional } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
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

/** How long a silent Redis may hold the epoch read before the check fails open. */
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
 * tag asks the registry again whenever it builds a new disk from it. A hit
 * that came back unpinned would let every new box follow `app:stable` upstream
 * instead.
 */
@Injectable()
export class ImageResolverService {
  // How long a catalog miss is served without re-reading the catalog. A miss
  // only means the pull has not landed in this replica's catalog view yet: the
  // pull may be registering on another replica, and caching the miss forever
  // would keep handing runners an unpinned ref long after the row exists. The
  // bound costs one catalog re-read per still-missing ref per replica per
  // window, and the failure-driven refresh fallback above still covers the
  // storm case.
  private static readonly CATALOG_MISS_TTL_MS = 60_000
  // How long a catalog hit is served without re-reading the catalog. A hit
  // pins the digest the catalog recorded, so it has no staleness of its own
  // the way a miss does — but the row it resolved through can still move or
  // disappear in ways this replica never learns (a missed epoch window, a
  // failed bump), and an unbounded hit would keep serving a digest the
  // catalog no longer stands behind for the replica's whole lifetime. The
  // bound costs one catalog re-read per still-cached ref per replica per
  // window.
  private static readonly CATALOG_HIT_TTL_MS = 600_000
  // The cross-replica staleness cost ceiling: one shared-epoch read per
  // organization per replica per interval, however many resolves land in the
  // window. Inside it a rebinding tag can still serve its old digest here for
  // at most the interval; that is the approved trade for not reading Redis on
  // every resolve.
  private static readonly IMAGE_CATALOG_EPOCH_CHECK_INTERVAL_MS = 1_000
  // Sentinel for an organization this replica has never recorded an epoch
  // for: every real epoch (a Redis INCR result, so >= 1) differs from it,
  // which is what makes the first check record instead of skip.
  private static readonly CATALOG_EPOCH_UNSEEN = -1

  private readonly logger = new Logger(ImageResolverService.name)
  // Catalog hits expire on their own bounded window (see CATALOG_HIT_TTL_MS),
  // through LRU eviction, or on a local org invalidation, whichever comes
  // first; misses expire on their shorter TTL (see the loader). A write on
  // another replica bumps the shared epoch instead, and this replica's
  // throttled check (one read per organization per interval) drops the
  // entries minted under an older epoch when it sees the bump; a failed
  // epoch read leaves the stale value standing until the next window, with
  // the failure-driven refresh fallback beneath it. Singleflight coalesces
  // the expensive catalog JOINs and the epoch reads.
  private readonly catalogCache = new TtlLruCache<string, ResolvedImage>(10_000, Number.MAX_SAFE_INTEGER)
  // Credential additions/removals can take 60s to affect proxy routing. Only
  // the boolean route is cached, never credentials themselves; cold PG reads
  // for the same org/host/repository are coalesced.
  private readonly credentialCache = new TtlLruCache<string, boolean>(10_000, 60_000)
  private readonly singleflight = new Singleflight()
  // Prevents an invalidated loader from writing its old result back. It is an
  // accepted consistency tradeoff that a request joining the old in-flight
  // load may receive that result once; later requests must reload.
  private readonly catalogGenerations = new Map<string, number>()
  // The one allocator every stored organization generation is drawn from.
  // Monotonic and process-global, so a value once minted never comes back:
  // any invalidation — this replica's own or the epoch check's — retires
  // every loader that read a smaller generation, and a loader whose fill was
  // skipped by a bump that landed after it merely loses one fill.
  private nextOrgGeneration = 0
  // The shared epoch this replica has last accounted for, per organization.
  // Its own invalidations record the INCR reply; the throttled check records
  // what the shared epoch reads when it retires local entries. A missing
  // record reads as CATALOG_EPOCH_UNSEEN, so the first check always compares.
  private readonly lastSeenEpoch = new Map<string, number>()
  // When this replica last ran or joined the throttled epoch read, per
  // organization: the gate that keeps the shared read to one per interval.
  private readonly lastEpochCheckAt = new Map<string, number>()

  constructor(
    @InjectRepository(ImageVersion)
    private readonly versionRepository: Repository<ImageVersion>,
    private readonly registryCredentials: RegistryCredentialService,
    // Optional so a directly constructed instance (tests, tooling) degrades
    // to local-only invalidation; every deployment provides the shared client.
    @Optional() @InjectRedis() private readonly redis?: Redis,
  ) {}

  // Org-wide invalidation deliberately favors a simple, reliable fallback over
  // per-ref dependency tracking. Many distinct first pulls or a registry outage
  // can repeatedly flush every ref and amplify PG/Redis traffic; keeping the
  // optimistic create path cheap is preferred over optimizing that rare storm.
  invalidateOrganization(organizationId: string): void {
    // Cross-replica invalidation is an INCR, not a delete: other replicas read
    // the epoch on their throttled checks and drop the entries minted under an
    // older one. Fire-and-forget — the local entries are already dropped below,
    // and a failed bump leaves the shared epoch standing until the next write.
    // The reply records what this replica already knows, so its own next check
    // does not clear again. But the reply can embody a bump another replica
    // wrote while this INCR was in flight, and recording it as seen alone
    // would mask that remote invalidation for entries cached in the meantime;
    // the reply therefore retires the local entries as well — pure memory, no
    // IO, and at worst one lost fill for a loader still in flight. A failed
    // bump leaves the record untouched, and the next check then sees a remote
    // value it has not accounted for and clears once redundantly — harmless,
    // bounded by the check interval.
    void this.redis
      ?.incr(this.catalogEpochKey(organizationId))
      .then((epoch) => {
        this.lastSeenEpoch.set(organizationId, epoch)
        this.invalidateLocalCatalogEntries(organizationId)
      })
      .catch((error) =>
        this.logger.warn(`Failed to bump the image catalog epoch for ${organizationId}: ${this.errorMessage(error)}`),
      )
    this.invalidateLocalCatalogEntries(organizationId)
  }

  // The organization's shared catalog epoch, bumped by every replica's
  // invalidateOrganization and read by this one's throttled check.
  private catalogEpochKey(organizationId: string): string {
    return `image:catalog-epoch:${organizationId}`
  }

  // Retire the organization's local catalog answers: the generation bump makes
  // any loader that read the smaller one drop its fill, and the delete drops
  // the served entries themselves. Deliberately Redis-free — the public
  // invalidation owns the shared epoch, and the throttled check reuses this
  // for the remote-detection path, which has no bump of its own to write.
  private invalidateLocalCatalogEntries(organizationId: string): void {
    this.setOrgGeneration(organizationId)
    this.catalogCache.deleteWhere((key) => key.startsWith(`${organizationId}\n`))
  }

  private setOrgGeneration(organizationId: string): void {
    this.catalogGenerations.set(organizationId, ++this.nextOrgGeneration)
  }

  // The stale-hit guard: a tag that rebound (or an image that was deleted) on
  // another replica only retires this replica's cached answers when this check
  // notices the shared epoch moved. At most one shared read per organization
  // per interval — the approved hot-path IO ceiling — and resolves landing
  // inside the window skip it entirely, while concurrent first checks share
  // one read through the singleflight. The gate and the singleflight entry are
  // decided back-to-back with no await between, so a resolve either joins the
  // read in flight or finds the window's timestamp already recorded: never a
  // second read for the same window. Returns undefined when no read is due, so
  // the caller skips the await boundary and a gated resolve costs no microtask
  // on top of the pre-epoch flow.
  private checkCatalogEpoch(organizationId: string): Promise<void> | undefined {
    if (!this.redis) return undefined
    const lastCheckedAt = this.lastEpochCheckAt.get(organizationId)
    if (
      lastCheckedAt !== undefined &&
      Date.now() - lastCheckedAt < ImageResolverService.IMAGE_CATALOG_EPOCH_CHECK_INTERVAL_MS
    ) {
      return undefined
    }
    return this.singleflight.run(
      `catalog-epoch:${organizationId}`,
      async () => {
        try {
          const raw = await this.boundedCatalogEpochRead(this.redis as Redis, this.catalogEpochKey(organizationId))
          const remote = raw === null ? 0 : Number(raw)
          const lastSeen = this.lastSeenEpoch.get(organizationId) ?? ImageResolverService.CATALOG_EPOCH_UNSEEN
          if (Number.isFinite(remote) && remote !== lastSeen) {
            // The shared epoch moved under us: everything cached for this
            // organization answered an epoch that no longer stands.
            this.invalidateLocalCatalogEntries(organizationId)
            this.lastSeenEpoch.set(organizationId, remote)
          }
        } catch (error) {
          // Fail open: the local entries stand until the next window, where the
          // next check and the pull-failure fallback remain the repair paths.
          this.logger.warn(`Failed to read the image catalog epoch for ${organizationId}: ${this.errorMessage(error)}`)
        } finally {
          this.lastEpochCheckAt.set(organizationId, Date.now())
        }
      },
      'image.catalog_epoch_sf_wait',
    )
  }

  // A connected-but-silent Redis never rejects its GET, and this read sits on
  // the resolve path: bound it with the same deadline the request-path quota
  // evals use (box-creation-quota.service.ts aligns its constant with this
  // one). The deadline rejects the wait, not the GET, so a rejection that
  // lands after the deadline won must not surface as an unhandled one.
  private boundedCatalogEpochRead(redis: Redis, key: string): Promise<string | null> {
    const read = redis.get(key)
    read.catch(() => undefined)
    let timer: ReturnType<typeof setTimeout> | undefined
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error('image catalog epoch read timed out')), CATALOG_EPOCH_READ_TIMEOUT_MS)
    })
    return Promise.race([read, deadline]).finally(() => clearTimeout(timer))
  }

  private errorMessage(error: unknown): string {
    return error instanceof Error ? error.message : String(error)
  }

  @WithInstrumentation('image.resolve')
  async resolve(organization: Organization, image: string | undefined): Promise<ResolvedImage> {
    if (isCuratedSelector(image)) {
      return { ref: assertSupportedImage(image), isOrgOwned: false }
    }

    // Before the catalog and credential reads: the answer below must not be
    // served from a cache the check is about to retire. The curated path above
    // stays free of the shared read — it never consults the catalog cache.
    // Gated windows answer undefined, so a throttled resolve pays no await.
    const epochCheck = this.checkCatalogEpoch(organization.id)
    if (epochCheck) await epochCheck

    const ref = image as string
    const { host, repository, tag, digest } = parseImageRef(ref)
    const name = `${host}/${repository}`

    const catalog = this.resolveCatalog(organization, ref, name, digest, tag)
    const throughProxy = this.resolveCredentialRoute(organization.id, host, repository)
    // Accepted-window trade-off: the route is read concurrently with the
    // catalog, so a credential deleted while the catalog read is in flight can
    // still route this box through the proxy — the pull then fails and the
    // create can be retried. Re-reading the route after the catalog resolved
    // costs every create an extra credential round trip and was declined
    // (performance-first); the exposure is one catalog read's duration, and
    // the failure mode is a retryable pull, not data damage.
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
    const cached = this.catalogCache.get(key)
    if (cached) return { ...cached }

    // The generation is captured before the lane key is built, the way the
    // runner lookup does it: a resolve arriving after an invalidation opens
    // its own query rather than joining the one in flight from before it,
    // whose stale answer it would receive once and whose fill the guard
    // would drop anyway. The fill guard below still protects the cache.
    const generation = this.catalogGenerations.get(organization.id) ?? 0
    const resolved = await this.singleflight.run(
      `catalog:${generation}:${key}`,
      async () => {
        const resolved = digest
          ? await this.resolveByDigest(organization, name, ref, digest)
          : await this.resolveByTag(organization, name, ref, tag ?? IMPLICIT_TAG)
        assertPinnedOnCatalogHit(resolved)
        if ((this.catalogGenerations.get(organization.id) ?? 0) === generation) {
          this.catalogCache.set(
            key,
            { ...resolved },
            resolved.imageId === undefined
              ? ImageResolverService.CATALOG_MISS_TTL_MS
              : ImageResolverService.CATALOG_HIT_TTL_MS,
          )
        }
        return resolved
      },
      'image.catalog_lookup_sf_wait',
    )
    return { ...resolved }
  }

  private async resolveCredentialRoute(organizationId: string, host: string, repository: string): Promise<boolean> {
    const key = `${organizationId}\n${host}\n${repository}`
    const cached = this.credentialCache.get(key)
    if (cached !== undefined) return cached

    return this.singleflight.run(
      `credential:${key}`,
      async () => {
        const route = await this.registryCredentials.routesThroughProxy(organizationId, host, repository)
        this.credentialCache.set(key, route)
        return route
      },
      'image.credential_lookup_sf_wait',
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
