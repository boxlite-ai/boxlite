/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { InternalServerErrorException } from '@nestjs/common'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import { Repository } from 'typeorm'
import type { Redis } from 'ioredis'
import { Organization } from '../../organization/entities/organization.entity'
import { RegistryCredentialService } from '../../registry/services/registry-credential.service'
import { ImageVersion } from '../entities/image-version.entity'
import { assertPinnedOnCatalogHit, ImageResolverService } from './image-resolver.service'

const DIGEST = `sha256:${'a'.repeat(64)}`
const NEW_DIGEST = `sha256:${'b'.repeat(64)}`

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
      const resolved = await new ImageResolverService(repository, noLogins).resolve(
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
      await new ImageResolverService(repository, noLogins).resolve(organization, 'python')
      expect(createQueryBuilder).not.toHaveBeenCalled()
    })
  })

  describe('catalog hits', () => {
    it('pins a tag to the digest the catalog has it pointing at', async () => {
      const { repository } = makeRepository({ digest: DIGEST, imageId: 'img-1' })

      const resolved = await new ImageResolverService(repository, noLogins).resolve(organization, 'quay.io/acme/app:v1')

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

      const resolved = await new ImageResolverService(repository, noLogins).resolve(organization, 'quay.io/acme/app')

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
      const resolving = new ImageResolverService(repository, registryCredentials as any).resolve(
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

      const resolved = await new ImageResolverService(repository, noLogins).resolve(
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
      const service = new ImageResolverService(repository, noLogins)

      await service.resolve(organization, 'quay.io/acme/app:v1')
      await service.resolve(organization, `quay.io/acme/app@${DIGEST}`)

      expect(conditions.filter((c) => c.includes('"deletedAt" IS NULL'))).toHaveLength(2)
    })
  })

  describe('catalog misses', () => {
    it('passes a tag through unchanged rather than inventing a digest', async () => {
      const { repository } = makeRepository(undefined)

      const resolved = await new ImageResolverService(repository, noLogins).resolve(organization, 'quay.io/acme/app:v1')

      expect(resolved).toEqual({ ref: 'quay.io/acme/app:v1', isOrgOwned: true })
    })

    it('leaves a bare repository exactly as typed', async () => {
      const { repository } = makeRepository(undefined)

      const resolved = await new ImageResolverService(repository, noLogins).resolve(organization, 'quay.io/acme/app')

      // `latest` is what the catalog was searched for, not something to write
      // into the ref: a runner resolves a bare repository the same way.
      expect(resolved.ref).toBe('quay.io/acme/app')
      expect(resolved.imageId).toBeUndefined()
    })

    it('keeps an already-pinned ref when the catalog does not know it', async () => {
      const { repository } = makeRepository(undefined)

      const resolved = await new ImageResolverService(repository, noLogins).resolve(
        organization,
        `quay.io/acme/app@${DIGEST}`,
      )

      expect(resolved).toEqual({ ref: `quay.io/acme/app@${DIGEST}`, isOrgOwned: true })
    })
  })

  describe('resolution cache', () => {
    it('coalesces 100 concurrent catalog and credential reads and returns independent results', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const registryCredentials = { routesThroughProxy: jest.fn(async () => false) }
      const service = new ImageResolverService(repository, registryCredentials as any)

      const results = await Promise.all(
        Array.from({ length: 100 }, () => service.resolve(organization, 'quay.io/acme/app:v1')),
      )
      await service.resolve(organization, 'quay.io/acme/app:v1')

      expect(createQueryBuilder).toHaveBeenCalledTimes(1)
      expect(registryCredentials.routesThroughProxy).toHaveBeenCalledTimes(1)
      expect(results[0]).not.toBe(results[1])
      results[0].ref = 'mutated'
      expect(results[1].ref).toBe(`quay.io/acme/app@${DIGEST}`)
    })

    it('expires only the credential route after 60 seconds', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const registryCredentials = { routesThroughProxy: jest.fn(async () => false) }
        const service = new ImageResolverService(repository, registryCredentials as any)
        await service.resolve(organization, 'quay.io/acme/app:v1')

        now.mockReturnValue(62_000)
        await service.resolve(organization, 'quay.io/acme/app:v1')

        expect(createQueryBuilder).toHaveBeenCalledTimes(1)
        expect(registryCredentials.routesThroughProxy).toHaveBeenCalledTimes(2)
      } finally {
        now.mockRestore()
      }
    })

    /**
     * A miss is not a fact about the image, only about this replica's catalog
     * view: the pull may be registering on another replica. So the miss is
     * cached for one bounded window — cheap while it is likely still true,
     * then re-read so a landing registration is seen — while a hit pins a
     * digest and has no such staleness to expire.
     */
    it('expires a catalog miss after its bounded window, then re-caches it briefly again', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository(undefined)
        const service = new ImageResolverService(repository, noLogins)
        await service.resolve(organization, 'quay.io/acme/app:v1')
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(createQueryBuilder).toHaveBeenCalledTimes(1)

        now.mockReturnValue(61_000)
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(createQueryBuilder).toHaveBeenCalledTimes(2)

        // The re-read miss is cached again, for another window.
        now.mockReturnValue(70_000)
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(createQueryBuilder).toHaveBeenCalledTimes(2)
      } finally {
        now.mockRestore()
      }
    })

    it('keeps a catalog hit alive well past the miss window', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const service = new ImageResolverService(repository, noLogins)
        await service.resolve(organization, 'quay.io/acme/app:v1')

        now.mockReturnValue(1_000 + 24 * 60 * 60 * 1000)
        const resolved = await service.resolve(organization, 'quay.io/acme/app:v1')

        expect(createQueryBuilder).toHaveBeenCalledTimes(1)
        expect(resolved.imageId).toBe('img-1')
      } finally {
        now.mockRestore()
      }
    })

    it('retries a failed catalog read without caching the failure', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      jest.mocked(builder.getRawOne).mockRejectedValueOnce(new Error('database unavailable'))
      const service = new ImageResolverService(repository, noLogins)
      await expect(service.resolve(organization, 'quay.io/acme/app:v1')).rejects.toThrow('database unavailable')

      jest.mocked(builder.getRawOne).mockResolvedValue({ digest: DIGEST, imageId: 'img-1' })
      await expect(service.resolve(organization, 'quay.io/acme/app:v1')).resolves.toMatchObject({
        ref: `quay.io/acme/app@${DIGEST}`,
      })
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('retries a failed credential read without caching the failure', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const registryCredentials = {
        routesThroughProxy: jest.fn().mockRejectedValueOnce(new Error('database unavailable')).mockResolvedValue(false),
      }
      const service = new ImageResolverService(repository, registryCredentials as any)
      await expect(service.resolve(organization, 'quay.io/acme/app:v1')).rejects.toThrow('database unavailable')
      await service.resolve(organization, 'quay.io/acme/app:v1')

      expect(registryCredentials.routesThroughProxy).toHaveBeenCalledTimes(2)
      expect(createQueryBuilder).toHaveBeenCalledTimes(1)
    })

    it('invalidates only the requested organization', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const service = new ImageResolverService(repository, noLogins)
      const otherOrganization = { id: 'org-2' } as Organization
      await service.resolve(organization, 'quay.io/acme/app:v1')
      await service.resolve(otherOrganization, 'quay.io/acme/app:v1')

      service.invalidateOrganization('org-1')
      await service.resolve(organization, 'quay.io/acme/app:v1')
      await service.resolve(otherOrganization, 'quay.io/acme/app:v1')

      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('keeps a warm tag entry when another organization invalidates', async () => {
      const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
      const service = new ImageResolverService(repository, noLogins)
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

      await service.resolve(otherOrganization, tagRef)
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })

    it('does not write an in-flight result invalidated before its loader completes', async () => {
      const { repository, createQueryBuilder } = makeRepository(undefined)
      const builder = repository.createQueryBuilder('version')
      let finish!: (value: { digest: string; imageId: string }) => void
      jest.mocked(builder.getRawOne).mockReturnValue(new Promise((resolve) => (finish = resolve)))
      const service = new ImageResolverService(repository, noLogins)
      const first = service.resolve(organization, 'quay.io/acme/app:v1')
      await Promise.resolve()
      service.invalidateOrganization('org-1')
      finish({ digest: DIGEST, imageId: 'img-1' })
      await first

      await service.resolve(organization, 'quay.io/acme/app:v1')
      expect(createQueryBuilder).toHaveBeenCalledTimes(3)
    })
  })

  /**
   * The shared epoch is the cross-replica part of the contract: a write on
   * another replica bumps `image:catalog-epoch:<org>` without telling this
   * one, so this one's cached answers are only retired when its throttled
   * check reads that epoch and finds it moved. The client mocks here are
   * stateful — INCR moves the epoch, GET reports it — which is exactly what
   * two replicas see through one Redis.
   */
  describe('cross-replica epoch guard', () => {
    function makeSharedRedis() {
      let epoch = 0
      return {
        redis: {
          incr: jest.fn(async () => ++epoch),
          get: jest.fn(async () => String(epoch)),
        } as unknown as Redis,
      }
    }

    it('retires a cached tag answer when another replica moves the shared epoch', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const builder = repository.createQueryBuilder('version')
        const { redis } = makeSharedRedis()
        const other = new ImageResolverService(repository, noLogins, redis)
        const service = new ImageResolverService(repository, noLogins, redis)
        const first = await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(first.ref).toBe(`quay.io/acme/app@${DIGEST}`)

        // Another replica registers a pull under the same tag: its
        // invalidation bumps the shared epoch, and the catalog row moves to
        // the build that pull recorded.
        other.invalidateOrganization(organization.id)
        jest.mocked(builder.getRawOne).mockResolvedValue({ digest: NEW_DIGEST, imageId: 'img-1' })
        now.mockReturnValue(3_000)
        const second = await service.resolve(organization, 'quay.io/acme/app:v1')

        expect(second.ref).toBe(`quay.io/acme/app@${NEW_DIGEST}`)
        expect(redis.get).toHaveBeenCalledTimes(2) // this replica's two windows
        expect(redis.incr).toHaveBeenCalledTimes(1) // the other replica's bump
        // One catalog read per window; the first call is the test's own
        // builder grab, the way this file's counts have always read.
        expect(createQueryBuilder).toHaveBeenCalledTimes(3)
      } finally {
        now.mockRestore()
      }
    })

    it('reads the shared epoch at most once per organization per interval', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const { redis } = makeSharedRedis()
        const service = new ImageResolverService(repository, noLogins, redis)
        await service.resolve(organization, 'quay.io/acme/app:v1')
        await service.resolve(organization, 'quay.io/acme/app:v1')
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(redis.get).toHaveBeenCalledTimes(1) // one read for the whole window

        now.mockReturnValue(2_500)
        await service.resolve(organization, 'quay.io/acme/app:v1')

        expect(redis.get).toHaveBeenCalledTimes(2) // the window elapsed, one more
        expect(createQueryBuilder).toHaveBeenCalledTimes(1) // an unchanged epoch left the cache alone
      } finally {
        now.mockRestore()
      }
    })

    it('shares one epoch read across concurrent resolves of the same organization', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        let releaseEpoch!: (value: string) => void
        const redis = {
          incr: jest.fn(async () => 1),
          get: jest.fn(() => new Promise<string>((resolve) => (releaseEpoch = resolve))),
        }
        const service = new ImageResolverService(repository, noLogins, redis as unknown as Redis)

        const resolving = Promise.all(
          Array.from({ length: 5 }, () => service.resolve(organization, 'quay.io/acme/app:v1')),
        )
        await Promise.resolve()
        releaseEpoch('0')
        await resolving

        // The leader read the epoch once; the four joiners waited on it, and
        // the catalog JOIN coalesced behind the same lane.
        expect(redis.get).toHaveBeenCalledTimes(1)
        expect(createQueryBuilder).toHaveBeenCalledTimes(1)
      } finally {
        now.mockRestore()
      }
    })

    it('fails open on a failed epoch read and keeps the cached answer', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const builder = repository.createQueryBuilder('version')
        const redis = {
          incr: jest.fn(async () => 1),
          get: jest.fn(async () => '0'),
        }
        const service = new ImageResolverService(repository, noLogins, redis as unknown as Redis)
        await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(createQueryBuilder).toHaveBeenCalledTimes(2) // the test's builder grab, plus the cached read

        // The shared epoch moved elsewhere, but this replica's read failed:
        // the answer stands, the failure is logged with the organization, and
        // nothing is re-read.
        jest.mocked(redis.get).mockRejectedValueOnce(new Error('redis unavailable'))
        const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)
        now.mockReturnValue(3_000)
        const stale = await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(warn).toHaveBeenCalledWith(expect.stringContaining('org-1'))
        expect(stale.ref).toBe(`quay.io/acme/app@${DIGEST}`)
        expect(createQueryBuilder).toHaveBeenCalledTimes(2)

        // The next window reads successfully and retires the stale entry.
        jest.mocked(redis.get).mockResolvedValueOnce('5')
        jest.mocked(builder.getRawOne).mockResolvedValue({ digest: NEW_DIGEST, imageId: 'img-1' })
        now.mockReturnValue(5_000)
        const fresh = await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(fresh.ref).toBe(`quay.io/acme/app@${NEW_DIGEST}`)
        expect(createQueryBuilder).toHaveBeenCalledTimes(3)
      } finally {
        now.mockRestore()
      }
    })

    it('does not fail invalidateOrganization when its own epoch bump fails', async () => {
      const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
      try {
        const { repository, createQueryBuilder } = makeRepository({ digest: DIGEST, imageId: 'img-1' })
        const builder = repository.createQueryBuilder('version')
        const redis = {
          incr: jest.fn(async () => {
            throw new Error('redis unavailable')
          }),
          get: jest.fn(async () => '0'),
        }
        const service = new ImageResolverService(repository, noLogins, redis as unknown as Redis)
        await service.resolve(organization, 'quay.io/acme/app:v1')
        const warn = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

        // The local entries are dropped either way; the failed bump is only a
        // logged warning, never a throw or an unhandled rejection.
        expect(() => service.invalidateOrganization(organization.id)).not.toThrow()
        await new Promise((resolve) => setTimeout(resolve, 0))
        expect(warn).toHaveBeenCalledWith(expect.stringContaining('org-1'))

        // The shared epoch can still have moved (the bump that failed here
        // succeeded elsewhere): the next check reads it and takes the fresh
        // answer.
        jest.mocked(redis.get).mockResolvedValueOnce('4')
        jest.mocked(builder.getRawOne).mockResolvedValue({ digest: NEW_DIGEST, imageId: 'img-1' })
        now.mockReturnValue(3_000)
        const resolved = await service.resolve(organization, 'quay.io/acme/app:v1')
        expect(resolved.ref).toBe(`quay.io/acme/app@${NEW_DIGEST}`)
        expect(createQueryBuilder).toHaveBeenCalledTimes(3)
      } finally {
        now.mockRestore()
      }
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
      new ImageResolverService(makeRepository(row).repository, logins as unknown as RegistryCredentialService)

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
