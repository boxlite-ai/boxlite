/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InternalServerErrorException } from '@nestjs/common'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { Repository } from 'typeorm'
import { Redis } from 'ioredis'
import { Organization } from '../../organization/entities/organization.entity'
import { RegistryCredentialService } from '../../registry/services/registry-credential.service'
import { ImageVersion } from '../entities/image-version.entity'
import { assertPinnedOnCatalogHit, ImageResolverService } from './image-resolver.service'

const DIGEST = `sha256:${'a'.repeat(64)}`

/**
 * The shared Redis client's catalog surface. `get` answers epoch "0" (a key
 * that was never bumped); tests that need an epoch of their own override it.
 */
function makeRedis() {
  return {
    get: jest.fn(async () => null),
    incr: jest.fn(async () => 1),
  } as unknown as Redis & { get: jest.Mock; incr: jest.Mock }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (error: Error) => void
  const promise = new Promise<T>((yes, no) => {
    resolve = yes
    reject = no
  })
  return { promise, resolve, reject }
}

describe('ImageResolverService', () => {
  const organization = { id: 'org-1' } as Organization
  /** An organization with no registered logins, which every pull before them was. */
  const noLogins = { routesThroughProxy: jest.fn(async () => false) } as unknown as RegistryCredentialService

  /**
   * Records the where-clauses and the values bound to them, so a test can assert
   * what was asked, not just what came back. The values matter as much as the
   * clauses: a lookup by the wrong tag name still searches by tag.
   */
  function makeRepository(row: Record<string, string> | undefined) {
    const conditions: string[] = []
    const parameters: Record<string, unknown> = {}
    const record = (clause: string, bound?: Record<string, unknown>) => {
      conditions.push(clause)
      Object.assign(parameters, bound)
      return builder
    }
    const builder = {
      innerJoin: jest.fn(() => builder),
      where: jest.fn(record),
      andWhere: jest.fn(record),
      select: jest.fn(() => builder),
      addSelect: jest.fn(() => builder),
      getRawOne: jest.fn(async () => row),
    }
    const createQueryBuilder = jest.fn(() => builder)
    return {
      repository: { createQueryBuilder } as unknown as Repository<ImageVersion>,
      createQueryBuilder,
      conditions,
      parameters,
    }
  }

  describe('curated selectors', () => {
    it.each([
      [undefined, 'boxlite-agent-base'],
      ['base', 'boxlite-agent-base'],
      ['python', 'boxlite-agent-python'],
      ['ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0', 'boxlite-agent-node'],
    ])('resolves %s from the curated set', async (selector, expected) => {
      const { repository } = makeRepository(undefined)
      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        selector as string | undefined,
      )

      expect(resolved.ref).toContain(expected)
      expect(resolved.isOrgOwned).toBe(false)
      expect(resolved.imageId).toBeUndefined()
    })

    /**
     * The curated path is what every caller took before the catalog existed, so
     * it must not start paying for it. Asserted on the query builder rather than
     * the result, because the right answer is what a broken version returns too.
     */
    it('reaches no database at all', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      await new ImageResolverService(repository, noLogins, makeRedis()).resolve(organization, 'python')
      expect(createQueryBuilder).not.toHaveBeenCalled()
    })
  })

  describe('catalog hits', () => {
    it('pins a tag to the digest the catalog has it pointing at', async () => {
      const { repository } = makeRepository({ digest: DIGEST, imageId: 'img-1' })

      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        'quay.io/acme/app:v1',
      )

      expect(resolved).toEqual({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true, imageId: 'img-1' })
    })

    /**
     * Which tag, not just that a tag was used. `latest` is the name the registry
     * serves a bare repository under, so it is the name the registrar records —
     * and a lookup that searched for anything else would miss its own row and
     * re-resolve the reference forever.
     */
    it('looks a bare repository up under the tag the registry serves it as', async () => {
      const { repository, conditions, parameters } = makeRepository({ digest: DIGEST, imageId: 'img-1' })

      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        'quay.io/acme/app',
      )

      expect(conditions).toContain('tag.name = :tag')
      expect(parameters.tag).toBe('latest')
      expect(resolved.ref).toBe(`quay.io/acme/app@${DIGEST}`)
    })

    it('starts the registry credential lookup before the catalog query completes', async () => {
      const { repository } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      let finishCatalog!: (value: undefined) => void
      jest.mocked(builder.getRawOne).mockReturnValue(new Promise<undefined>((resolve) => (finishCatalog = resolve)))
      const registryCredentials = { routesThroughProxy: jest.fn(async () => false) }
      const resolving = new ImageResolverService(repository, registryCredentials as any, makeRedis()).resolve(
        organization,
        'quay.io/acme/app:v1',
      )
      await Promise.resolve()

      expect(registryCredentials.routesThroughProxy).toHaveBeenCalledWith('org-1', 'quay.io', 'acme/app')
      finishCatalog(undefined)
      await resolving
    })

    it('reports the row for a ref the caller already pinned', async () => {
      const { repository } = makeRepository({ imageId: 'img-1' })

      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        `quay.io/acme/app@${DIGEST}`,
      )

      expect(resolved).toEqual({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true, imageId: 'img-1' })
    })

    /**
     * Deleting an image is the only thing that picks up a tag that moved
     * upstream, so a soft-deleted row resolving would close the one escape
     * hatch there is.
     */
    it('excludes soft-deleted images from every lookup', async () => {
      const { repository, conditions } = makeRepository(undefined)
      const service = new ImageResolverService(repository, noLogins, makeRedis())

      await service.resolve(organization, 'quay.io/acme/app:v1')
      await service.resolve(organization, `quay.io/acme/app@${DIGEST}`)

      expect(conditions.filter((c) => c.includes('"deletedAt" IS NULL'))).toHaveLength(2)
    })
  })

  describe('catalog misses', () => {
    it('passes a tag through unchanged rather than inventing a digest', async () => {
      const { repository } = makeRepository(undefined)

      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        'quay.io/acme/app:v1',
      )

      expect(resolved).toEqual({ ref: 'quay.io/acme/app:v1', isOrgOwned: true })
    })

    it('leaves a bare repository exactly as typed', async () => {
      const { repository } = makeRepository(undefined)

      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        'quay.io/acme/app',
      )

      // `latest` is what the catalog was searched for, not something to write
      // into the ref: a runner resolves a bare repository the same way.
      expect(resolved.ref).toBe('quay.io/acme/app')
      expect(resolved.imageId).toBeUndefined()
    })

    it('keeps an already-pinned ref when the catalog does not know it', async () => {
      const { repository } = makeRepository(undefined)

      const resolved = await new ImageResolverService(repository, noLogins, makeRedis()).resolve(
        organization,
        `quay.io/acme/app@${DIGEST}`,
      )

      expect(resolved).toEqual({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true })
    })
  })

  describe('resolution cache', () => {
    it('coalesces 100 concurrent catalog and credential reads and returns independent results', async () => {
      // Digest lookups are the cacheable path; tag misses and cache-promotion
      // are exercised in the tag-epoch block below.
      const { repository, createQueryBuilder } = makeRepository({ imageId: 'img-1' })
      const registryCredentials = { routesThroughProxy: jest.fn(async () => false) }
      const service = new ImageResolverService(repository, registryCredentials as any, makeRedis())
      const digestRef = `quay.io/acme/app@${DIGEST}`

      const results = await Promise.all(Array.from({ length: 100 }, () => service.resolve(organization, digestRef)))
      await service.resolve(organization, digestRef)

      expect(createQueryBuilder).toHaveBeenCalledTimes(1)
      expect(registryCredentials.routesThroughProxy).toHaveBeenCalledTimes(2)
      expect(results[0]).not.toBe(results[1])
      results[0].ref = 'mutated'
      expect(results[1].ref).toBe(digestRef)
    })

    it('expires catalog entries after ten seconds and always revalidates sequential credential reads', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ imageId: 'img-1' })
        const registryCredentials = { routesThroughProxy: jest.fn(async () => false) }
        const service = new ImageResolverService(repository, registryCredentials as any, makeRedis())
        await service.resolve(organization, `quay.io/acme/app@${DIGEST}`)

        now.mockReturnValue(12_000)
        await service.resolve(organization, `quay.io/acme/app@${DIGEST}`)

        expect(createQueryBuilder).toHaveBeenCalledTimes(2)
        expect(registryCredentials.routesThroughProxy).toHaveBeenCalledTimes(2)
      } finally {
        now.mockRestore()
      }
    })

    it('retries a failed catalog read without caching the failure', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      jest.mocked(builder.getRawOne).mockRejectedValueOnce(new Error('database unavailable'))
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      await expect(service.resolve(organization, 'quay.io/acme/app:v1')).rejects.toThrow('database unavailable')

      jest.mocked(builder.getRawOne).mockResolvedValue({ digest: DIGEST, imageId: 'img-1' })
      await expect(service.resolve(organization, 'quay.io/acme/app:v1')).resolves.toMatchObject({
        ref: `quay.io/acme/app@${DIGEST}`,
      })
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('retries a failed credential read without caching the failure', async () => {
      const { repository, createQueryBuilder } = makeRepository({ imageId: 'img-1' })
      const registryCredentials = {
        routesThroughProxy: jest.fn().mockRejectedValueOnce(new Error('database unavailable')).mockResolvedValue(false),
      }
      const service = new ImageResolverService(repository, registryCredentials as any, makeRedis())
      await expect(service.resolve(organization, `quay.io/acme/app@${DIGEST}`)).rejects.toThrow('database unavailable')
      await service.resolve(organization, `quay.io/acme/app@${DIGEST}`)

      expect(registryCredentials.routesThroughProxy).toHaveBeenCalledTimes(2)
      expect(createQueryBuilder).toHaveBeenCalledTimes(1)
    })

    it('invalidates only the requested organization', async () => {
      const { repository, createQueryBuilder } = makeRepository({ imageId: 'img-1' })
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      const otherOrganization = { id: 'org-2' } as Organization
      const digestRef = `quay.io/acme/app@${DIGEST}`
      await service.resolve(organization, digestRef)
      await service.resolve(otherOrganization, digestRef)

      service.invalidateOrganization('org-1')
      await service.resolve(organization, digestRef)
      await service.resolve(otherOrganization, digestRef)

      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    /**
     * Tag validity is gated on the invalidated organization's own generation,
     * not a process-global one: org-2's write retires org-2's warm tag answer
     * and leaves org-1's standing, so one tenant's image push cannot cost
     * every other tenant its warm tag entries.
     */
    it('keeps a warm tag entry when another organization invalidates', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      const otherOrganization = { id: 'org-2' } as Organization
      const tagRef = 'quay.io/acme/app:v1'
      await service.resolve(organization, tagRef)
      await service.resolve(otherOrganization, tagRef)
      expect(createQueryBuilder).toHaveBeenCalledTimes(2)

      service.invalidateOrganization('org-2')

      // org-1's entry answers from the cache; org-2 re-resolves its own tag.
      await service.resolve(organization, tagRef)
      await service.resolve(otherOrganization, tagRef)
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)

      // The invalidated organization's own tag is still picked up fresh.
      await service.resolve(otherOrganization, tagRef)
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('does not write an in-flight result invalidated before its loader completes', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      let finish!: (value: { digest: string; imageId: string }) => void
      jest.mocked(builder.getRawOne).mockReturnValue(new Promise((resolve) => (finish = resolve)))
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      const digestRef = `quay.io/acme/app@${DIGEST}`
      const first = service.resolve(organization, digestRef)
      await Promise.resolve()
      service.invalidateOrganization('org-1')
      finish({ digest: DIGEST, imageId: 'img-1' })
      await first

      await service.resolve(organization, digestRef)
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    /**
     * A caller that arrives after an invalidation must open its own query, not
     * join the one in flight from before it: joining would serve and cache the
     * pre-invalidation answer, and the fill guard only protects the cache. The
     * digest path echoes the caller's ref, so the row identity in the answer is
     * what tells the two reads apart.
     */
    it('starts a fresh query for a caller that arrives after an invalidation', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      const stale = deferred<{ digest: string; imageId: string }>()
      const fresh = deferred<{ digest: string; imageId: string }>()
      jest
        .mocked(builder.getRawOne)
        .mockReset()
        .mockImplementationOnce(() => stale.promise)
        .mockImplementationOnce(() => fresh.promise)
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      const digestRef = `quay.io/acme/app@${DIGEST}`

      const first = service.resolve(organization, digestRef)
      await Promise.resolve()
      service.invalidateOrganization('org-1')
      const second = service.resolve(organization, digestRef)
      await Promise.resolve()

      // The pre-change read is still in flight; the post-change caller must
      // have opened its own.
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)

      stale.resolve({ digest: `sha256:${'b'.repeat(64)}`, imageId: 'img-stale' })
      fresh.resolve({ digest: `sha256:${'c'.repeat(64)}`, imageId: 'img-fresh' })
      expect((await first).imageId).toBe('img-stale')
      expect((await second).imageId).toBe('img-fresh')

      // The invalidated answer was not cached: the next read is served from the
      // post-change entry without another query.
      const third = await service.resolve(organization, digestRef)
      expect(third.imageId).toBe('img-fresh')
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    /**
     * A tag points wherever the organization last pushed it, so its resolution
     * is served from the local cache only while the organization's shared
     * epoch still stands. A bump on any replica — here simulated by the mock
     * Redis answering a newer epoch without a local invalidation — drops the
     * entry everywhere on the next create.
     */
    it('serves a second tag resolution within the epoch from the local cache', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const service = new ImageResolverService(repository, noLogins, makeRedis())

      const first = await service.resolve(organization, 'quay.io/acme/app:v1')
      const second = await service.resolve(organization, 'quay.io/acme/app:v1')

      expect(first).toEqual({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true, imageId: 'img-1' })
      expect(second).toEqual(first)
      expect(createQueryBuilder).toHaveBeenCalledTimes(1)
    })

    it('re-resolves a tag when the shared epoch moves and replaces the stale entry', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      const OLD = `sha256:${'b'.repeat(64)}`
      const NEW = `sha256:${'c'.repeat(64)}`
      jest
        .mocked(builder.getRawOne)
        .mockReset()
        .mockResolvedValueOnce({ digest: OLD, imageId: 'img-old' })
        .mockResolvedValueOnce({ digest: NEW, imageId: 'img-new' })
      const redis = makeRedis()
      let epoch = '0'
      redis.get.mockImplementation(async () => epoch)
      const service = new ImageResolverService(repository, noLogins, redis)

      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).ref).toBe(`quay.io/acme/app@${OLD}`)

      // Another replica's write bumped the epoch; this instance's local entry
      // still holds the old answer.
      epoch = '1'
      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).ref).toBe(`quay.io/acme/app@${NEW}`)
      // One grab plus one query per resolve: the bump forced the re-resolve.
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)

      // The replacement is the entry the new epoch serves.
      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).ref).toBe(`quay.io/acme/app@${NEW}`)
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('degrades to local-only invalidation when the epoch read fails', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const redis = makeRedis()
      redis.get.mockRejectedValue(new Error('Redis unavailable'))
      const service = new ImageResolverService(repository, noLogins, redis)

      const first = await service.resolve(organization, 'quay.io/acme/app:v1')
      const second = await service.resolve(organization, 'quay.io/acme/app:v1')
      expect(second).toEqual(first)
      expect(createQueryBuilder).toHaveBeenCalledTimes(1)

      // With Redis down the local generation still gates the cache: the write
      // invalidation forces a re-resolve instead of leaving the stale entry.
      service.invalidateOrganization('org-1')
      await service.resolve(organization, 'quay.io/acme/app:v1')
      expect(createQueryBuilder).toHaveBeenCalledTimes(2)
    })

    /**
     * A Redis that stays connected but never answers does not reject its GET,
     * so the epoch read needs its own deadline: without one the read would hold
     * every tag resolution — including cache-hit serving — and the create that
     * asked for it. The deadline answers null, and resolution proceeds through
     * the local-generation fallback an unreachable Redis gets.
     */
    it('answers through the local fallback when a silent Redis stalls the epoch read', async () => {
      jest.useFakeTimers()
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const redis = makeRedis()
        redis.get.mockReturnValue(new Promise<string>(() => {}))
        const service = new ImageResolverService(repository, noLogins, redis)

        const resolving = service.resolve(organization, 'quay.io/acme/app:v1')
        await jest.advanceTimersByTimeAsync(1_000)

        expect(await resolving).toEqual({
          ref: `quay.io/acme/app@${DIGEST}`,
          isOrgOwned: true,
          imageId: 'img-1',
        })
        // The fallback did not skip the catalog: the query ran once and its
        // answer is what the create receives.
        expect(createQueryBuilder).toHaveBeenCalledTimes(1)
      } finally {
        jest.useRealTimers()
      }
    })

    /**
     * A stalled Redis holds every epoch read open for its full deadline, so
     * unbounded concurrency would stack deadlines up behind it. The reads in
     * flight are capped: once the cap is reached a further read answers null
     * immediately instead of queueing, and resolution proceeds through the
     * local-generation fallback.
     */
    it('answers through the local fallback at once once the epoch read cap is reached', async () => {
      jest.useFakeTimers()
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const redis = makeRedis()
        redis.get.mockReturnValue(new Promise<string>(() => {}))
        const service = new ImageResolverService(repository, noLogins, redis)
        const cap = (ImageResolverService as any).CATALOG_EPOCH_MAX_IN_FLIGHT

        // Fill the cap with reads the silent Redis holds open.
        const stalled = Array.from({ length: cap }, () => service.resolve(organization, 'quay.io/acme/app:v1'))

        // The next read must not queue behind them — completing without any
        // timer advancing is the proof — and must not have opened a read of
        // its own.
        const probe = service.resolve(organization, 'quay.io/acme/app:v2')
        await expect(probe).resolves.toEqual({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true, imageId: 'img-1' })
        expect(redis.get).toHaveBeenCalledTimes(cap)
        // The fallback did not skip the catalog: the probe queried it and the
        // stalled reads never reached one.
        expect(createQueryBuilder).toHaveBeenCalledTimes(1)
        expect(stalled).toHaveLength(cap)
      } finally {
        jest.useRealTimers()
      }
    })

    /**
     * The per-organization generation map is lazily pruned: an entry an
     * organization has not touched for an hour is dropped on the next access.
     * The replacement is a freshly allocated generation, not the lost one, so
     * nothing minted under the retired number can be joined or served — the
     * next resolution re-validates against the shared Redis epoch and re-fills.
     */
    it('drops an organization generation that has been idle past its window', async () => {
      jest.useFakeTimers()
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const service = new ImageResolverService(repository, noLogins, makeRedis())

        await service.resolve(organization, 'quay.io/acme/app:v1')
        service.invalidateOrganization('org-1')
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect((service as any).orgCatalogGenerations.get('org-1')).toMatchObject({ generation: 2 })

        await jest.advanceTimersByTimeAsync(60 * 60 * 1000 + 1)

        // The prune is lazy: the access below drops the idle entry, claims a
        // never-before-used generation, and opens a fresh query instead of
        // serving the entry minted under the retired generation.
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect((service as any).orgCatalogGenerations.get('org-1')).toMatchObject({ generation: 3 })
        expect(createQueryBuilder).toHaveBeenCalledTimes(3)
      } finally {
        jest.useRealTimers()
      }
    })

    it('caps the organization generation map at its bound', async () => {
      const { repository } = makeRepository(undefined)
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      const cap = (ImageResolverService as any).ORG_GENERATION_MAX_ENTRIES
      const generations: Map<string, unknown> = (service as any).orgCatalogGenerations
      for (let index = 0; index < cap; index++) {
        generations.set(`org-${index}`, { generation: 1, touchedAt: Date.now() - 1 })
      }

      service.invalidateOrganization('org-new')

      expect(generations.size).toBe(cap)
      expect(generations.has('org-new')).toBe(true)
    })

    /**
     * The INCR that carries invalidation to the other replicas is
     * fire-and-forget: when it fails, the shared epoch token stands while this
     * instance's generation has already moved. An entry minted before the
     * invalidation must then not answer — by epoch alone it would still look
     * current.
     */
    it('re-resolves a tag whose entry predates an invalidation whose epoch bump failed', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      const OLD = `sha256:${'b'.repeat(64)}`
      const NEW = `sha256:${'c'.repeat(64)}`
      jest
        .mocked(builder.getRawOne)
        .mockReset()
        .mockResolvedValueOnce({ digest: OLD, imageId: 'img-old' })
        .mockResolvedValueOnce({ digest: NEW, imageId: 'img-new' })
      const redis = makeRedis()
      redis.get.mockResolvedValue('0')
      redis.incr.mockRejectedValue(new Error('Redis unavailable'))
      const service = new ImageResolverService(repository, noLogins, redis)

      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).imageId).toBe('img-old')

      service.invalidateOrganization('org-1')

      // The epoch token is unchanged, so only the entry's generation retires
      // it: the resolver asks the catalog again and answers with fresh row.
      // One builder was grabbed by the setup, one query served each resolve.
      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).imageId).toBe('img-new')
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)

      // The replacement entry is stamped with the new generation and serves.
      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).imageId).toBe('img-new')
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    /**
     * The same failure on the join: a caller arriving after an invalidation
     * whose epoch bump failed must open its own query, not join the lane in
     * flight from before it and persist the pre-invalidation answer.
     */
    it('opens a fresh tag query after an invalidation whose epoch bump failed', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      const stale = deferred<{ digest: string; imageId: string }>()
      const fresh = deferred<{ digest: string; imageId: string }>()
      jest
        .mocked(builder.getRawOne)
        .mockReset()
        .mockImplementationOnce(() => stale.promise)
        .mockImplementationOnce(() => fresh.promise)
      const redis = makeRedis()
      redis.get.mockResolvedValue('0')
      redis.incr.mockRejectedValue(new Error('Redis unavailable'))
      const service = new ImageResolverService(repository, noLogins, redis)

      const first = service.resolve(organization, 'quay.io/acme/app:v1')
      // The first caller must be inside its lane (epoch read + query) before
      // the invalidation lands.
      await new Promise((resolve) => setImmediate(resolve))
      service.invalidateOrganization('org-1')
      const second = service.resolve(organization, 'quay.io/acme/app:v1')
      await new Promise((resolve) => setImmediate(resolve))

      // One builder grab in the setup, one query per resolve: the post-change
      // caller opened its own query instead of joining the first lane.
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)

      stale.resolve({ digest: `sha256:${'b'.repeat(64)}`, imageId: 'img-stale' })
      fresh.resolve({ digest: `sha256:${'c'.repeat(64)}`, imageId: 'img-fresh' })
      expect((await first).imageId).toBe('img-stale')
      expect((await second).imageId).toBe('img-fresh')
    })

    /**
     * Evicting an organization's generation entry must not hand the lost
     * number back out: with the shared epoch unmoved, the re-issued number
     * would make the next caller join the lane still in flight from before
     * the eviction and persist its pre-eviction answer. The replacement is
     * drawn from the same monotonic counter as every other generation, so the
     * two numbers can never meet.
     */
    it('does not join a tag lane whose organization generation was evicted mid-flight', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      const stale = deferred<{ digest: string; imageId: string }>()
      const fresh = deferred<{ digest: string; imageId: string }>()
      jest
        .mocked(builder.getRawOne)
        .mockReset()
        .mockImplementationOnce(() => stale.promise)
        .mockImplementationOnce(() => fresh.promise)
      const redis = makeRedis()
      redis.get.mockResolvedValue('0')
      const service = new ImageResolverService(repository, noLogins, redis)

      const first = service.resolve(organization, 'quay.io/acme/app:v1')
      await new Promise((resolve) => setImmediate(resolve))
      // The write gives the map an entry to lose (its own bump retires the
      // lane the caller joined under); the shared epoch stands untouched.
      service.invalidateOrganization('org-1')

      // Evict org-1's entry: make it the map's oldest, then overflow the cap.
      const generations: Map<string, { generation: number; touchedAt: number }> = (service as any)
        .orgCatalogGenerations
      const cap = (ImageResolverService as any).ORG_GENERATION_MAX_ENTRIES
      const now = Date.now()
      const evicted = generations.get('org-1')
      if (!evicted) throw new Error('org-1 should hold a generation entry while its lane is in flight')
      evicted.touchedAt = now - 10_000
      while (generations.size < cap) generations.set(`org-fill-${generations.size}`, { generation: 1, touchedAt: now })
      ;(service as any).setOrgGeneration('org-over', 1)
      expect(generations.has('org-1')).toBe(false)

      const second = service.resolve(organization, 'quay.io/acme/app:v1')
      await new Promise((resolve) => setImmediate(resolve))

      // One builder grab in the setup, one query per resolve: the
      // post-eviction caller opened its own query instead of joining the lane
      // minted under the evicted generation.
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)

      stale.resolve({ digest: `sha256:${'b'.repeat(64)}`, imageId: 'img-stale' })
      fresh.resolve({ digest: `sha256:${'c'.repeat(64)}`, imageId: 'img-fresh' })
      expect((await first).imageId).toBe('img-stale')
      expect((await second).imageId).toBe('img-fresh')

      // The stale answer never reached the cache: the entry minted after the
      // eviction serves the next read.
      expect((await service.resolve(organization, 'quay.io/acme/app:v1')).imageId).toBe('img-fresh')
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('reads no shared epoch on the digest path', async () => {
      const { repository } = makeRepository({ imageId: 'img-1' })
      const redis = makeRedis()
      const service = new ImageResolverService(repository, noLogins, redis)
      const digestRef = `quay.io/acme/app@${DIGEST}`

      await service.resolve(organization, digestRef)
      await service.resolve(organization, digestRef)

      expect(redis.get).not.toHaveBeenCalled()
    })

    /**
     * A miss means "not pulled yet". Caching it would turn the next create
     * after the first pull into a miss too, so misses always re-query.
     */
    it('does not cache a tag miss', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const service = new ImageResolverService(repository, noLogins, makeRedis())

      const miss = await service.resolve(organization, 'quay.io/acme/app:v1')
      const again = await service.resolve(organization, 'quay.io/acme/app:v1')

      expect(miss).toEqual({ ref: 'quay.io/acme/app:v1', isOrgOwned: true })
      expect(again).toEqual(miss)
      expect(createQueryBuilder).toHaveBeenCalledTimes(2)
    })

    /**
     * A digest lookup answers an immutable row, so a miss means "not pulled
     * yet". Caching it would turn the next create after the first pull into a
     * miss too, so misses always re-query.
     */
    it('does not cache a digest miss', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      jest
        .mocked(builder.getRawOne)
        .mockReset()
        .mockResolvedValueOnce(undefined)
        .mockResolvedValueOnce({ imageId: 'img-1' })
      const service = new ImageResolverService(repository, noLogins, makeRedis())
      const digestRef = `quay.io/acme/app@${DIGEST}`

      const miss = await service.resolve(organization, digestRef)
      const hit = await service.resolve(organization, digestRef)

      expect(miss).toEqual({ ref: digestRef, isOrgOwned: true })
      expect(hit).toEqual({ ref: digestRef, isOrgOwned: true, imageId: 'img-1' })
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })
  })

  /**
   * A runner caches by the ref string it was handed, so an unpinned catalog hit
   * would leave which build a box gets depending on which runner it landed on.
   * The assertion is the only thing between that and a silent wrong answer, so
   * it is tested from both sides.
   */
  describe('assertPinnedOnCatalogHit', () => {
    it('rejects a hit that is not digest-pinned', () => {
      expect(() =>
        assertPinnedOnCatalogHit({ ref: 'quay.io/acme/app:v1', isOrgOwned: true, imageId: 'img-1' }),
      ).toThrow(InternalServerErrorException)
    })

    it('accepts a pinned hit, and a miss whatever its shape', () => {
      expect(() =>
        assertPinnedOnCatalogHit({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true, imageId: 'img-1' }),
      ).not.toThrow()
      expect(() => assertPinnedOnCatalogHit({ ref: 'quay.io/acme/app:v1', isOrgOwned: true })).not.toThrow()
    })
  })
  describe('private registries', () => {
    const PROXY = 'registry-proxy-abc.a.run.app'
    // acme registered a login for ghcr.io/acme/ and one for the whole of
    // Docker Hub's library/.
    const logins = {
      routesThroughProxy: jest.fn(
        async (_org: string, host: string, repository: string) =>
          (host === 'ghcr.io' && repository.startsWith('acme/')) ||
          (host === 'docker.io' && repository.startsWith('library/')),
      ),
    }
    const resolverWith = (row: Record<string, string> | undefined) =>
      new ImageResolverService(
        makeRepository(row).repository,
        logins as unknown as RegistryCredentialService,
        makeRedis(),
      )

    beforeEach(() => {
      process.env.REGISTRY_PROXY_HOST = PROXY
      logins.routesThroughProxy.mockClear()
    })

    afterEach(() => {
      delete process.env.REGISTRY_PROXY_HOST
      delete process.env.BOXLITE_IMAGE_REGISTRY_ALLOWLIST
    })

    it('hands a repository a login covers to the runner through the proxy', async () => {
      const resolved = await resolverWith(undefined).resolve(organization, 'ghcr.io/acme/app:1')

      expect(resolved.ref).toBe(`${PROXY}/org-1/ghcr.io/acme/app:1`)
      expect(logins.routesThroughProxy).toHaveBeenCalledWith('org-1', 'ghcr.io', 'acme/app')
    })

    it('leaves a repository no login covers on the direct path, where the allowlist admits it', async () => {
      process.env.BOXLITE_IMAGE_REGISTRY_ALLOWLIST = 'ghcr.io,docker.io'

      const resolved = await resolverWith(undefined).resolve(organization, 'ghcr.io/other/app:1')

      expect(resolved.ref).toBe('ghcr.io/other/app:1')
    })

    it('refuses a direct ref the allowlist does not admit, even after admission let it through', async () => {
      // Admission found a login; it was removed before this ran. Handing the
      // runner a direct ref now would skip the gate admission relied on.
      process.env.BOXLITE_IMAGE_REGISTRY_ALLOWLIST = 'docker.io'

      await expect(resolverWith(undefined).resolve(organization, 'ghcr.io/other/app:1')).rejects.toThrow(
        BadRequestError,
      )
    })

    it('keeps a catalog hit pinned when it goes through the proxy', async () => {
      const resolved = await resolverWith({ digest: DIGEST, imageId: 'image-1' }).resolve(
        organization,
        'ghcr.io/acme/app:1',
      )

      expect(resolved).toEqual({
        ref: `${PROXY}/org-1/ghcr.io/acme/app@${DIGEST}`,
        isOrgOwned: true,
        imageId: 'image-1',
      })
    })

    it('sends the three spellings of one Docker Hub image down one proxy path', async () => {
      const refs = await Promise.all(
        ['alpine:3.20', 'docker.io/alpine:3.20', 'library/alpine:3.20'].map(
          async (ref) => (await resolverWith(undefined).resolve(organization, ref)).ref,
        ),
      )

      expect(new Set(refs)).toEqual(new Set([`${PROXY}/org-1/docker.io/library/alpine:3.20`]))
    })

    it('answers a curated selector first, without asking about logins', async () => {
      // Even with a login for the curated image's host, the curated set wins
      // and nothing is looked up.
      logins.routesThroughProxy.mockImplementation(async () => true)
      const resolved = await resolverWith(undefined).resolve(organization, 'python')

      expect(resolved.ref).toContain('boxlite-agent-python')
      expect(resolved.ref).not.toContain(PROXY)
      expect(logins.routesThroughProxy).not.toHaveBeenCalled()
    })
  })
})
