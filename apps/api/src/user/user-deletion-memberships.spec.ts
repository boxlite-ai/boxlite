/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EventEmitterModule } from '@nestjs/event-emitter'
import { Test } from '@nestjs/testing'
import { getRepositoryToken } from '@nestjs/typeorm'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { DataSource, FindOperator } from 'typeorm'
import { User } from './user.entity'
import { CommerceInternalClient } from '../commerce/commerce-internal.client'
import { UserService } from './user.service'
import { ApiKey } from '../api-key/api-key.entity'
import { ApiKeyService } from '../api-key/api-key.service'
import { RedisLockProvider } from '../box/common/redis-lock.provider'
import { Domain } from '../box/entities/domain.entity'
import { BoxRepository } from '../box/repositories/box.repository'
import { BoxService } from '../box/services/box.service'
import { TypedConfigService } from '../config/typed-config.service'
import { EncryptionService } from '../encryption/encryption.service'
import { NotificationEmitter } from '../notification/gateways/notification-emitter.abstract'
import { NotificationService } from '../notification/services/notification.service'
import { Organization } from '../organization/entities/organization.entity'
import { OrganizationUser } from '../organization/entities/organization-user.entity'
import { OrganizationMemberRole } from '../organization/enums/organization-member-role.enum'
import { OrganizationRoleService } from '../organization/services/organization-role.service'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { Region } from '../region/entities/region.entity'
import { RegionService } from '../region/services/region.service'

async function createServices(sharedDefault: boolean) {
  const defaultOrg = Object.assign(new Organization(), { id: 'default' })
  const invitedOrg = Object.assign(new Organization(), { id: 'invited' })
  const membership = (organization: Organization, userId: string, isDefaultForUser: boolean) =>
    Object.assign(new OrganizationUser(), {
      organization,
      organizationId: organization.id,
      userId,
      isDefaultForUser,
      role: isDefaultForUser ? OrganizationMemberRole.OWNER : OrganizationMemberRole.MEMBER,
    })
  const memberships = [membership(defaultOrg, 'deleted', true), membership(invitedOrg, 'deleted', false)]
  const remainingMember = membership(sharedDefault ? defaultOrg : invitedOrg, 'remaining', false)
  memberships.push(remainingMember)
  const key = (organizationId: string, userId: string) =>
    Object.assign(new ApiKey(), { organizationId, userId, keyHash: `${organizationId}-${userId}` })
  const otherKey = key(remainingMember.organizationId, 'remaining')
  const keys = [key('default', 'deleted'), key('invited', 'deleted'), otherKey]
  const users = [Object.assign(new User(), { id: 'deleted' })]
  const organizations = [defaultOrg, invitedOrg]
  const domains = organizations.map((organization) =>
    Object.assign(new Domain(), { id: `${organization.id}-domain`, organizationId: organization.id }),
  )
  const rows = new Map<unknown, object[]>([
    [User, users],
    [Organization, organizations],
    [OrganizationUser, memberships],
    [ApiKey, keys],
    [Domain, domains],
  ])
  // Only the database boundary is replaced. Queries filter real entity rows and
  // remove uses object identity; organization deletion models its membership FK.
  const find = async (entity: unknown, { where }: { where: Record<string, unknown> }) =>
    (rows.get(entity) ?? []).filter((row) =>
      Object.entries(where).every(([field, value]) => {
        // TypeORM 0.3 ignores undefined where values by default.
        if (value === undefined) return true
        const actual = (row as Record<string, unknown>)[field]
        if (value instanceof FindOperator && value.type === 'not') return actual !== value.value
        return actual === value
      }),
    )
  const remove = async (entities: object | object[]) => {
    for (const entity of Array.isArray(entities) ? entities : [entities]) {
      for (const collection of rows.values()) {
        const index = collection.indexOf(entity)
        if (index >= 0) collection.splice(index, 1)
      }
      if (entity instanceof Organization) {
        for (let i = memberships.length - 1; i >= 0; i--) {
          if (memberships[i].organizationId === entity.id) memberships.splice(i, 1)
        }
      }
      if (entity instanceof OrganizationUser) {
        // TypeORM remove clears primary columns on the supplied entity.
        Object.assign(entity, { organizationId: undefined, userId: undefined })
      }
    }
  }
  const entityManager = {
    // This membership fixture contains no custom-domain configurations; real
    // PostgreSQL lifecycle tests cover tombstones and transactional rollback.
    query: async (sql: string) => {
      if (sql.startsWith('UPDATE custom_domain_config')) return [[], 0]
      throw new Error(`Unexpected fixture SQL: ${sql}`)
    },
    find,
    findOne: async (...args: Parameters<typeof find>) => (await find(...args))[0] ?? null,
    count: async (...args: Parameters<typeof find>) => (await find(...args)).length,
    save: async (entity: object) => entity,
    remove,
    delete: async (entity: unknown, criteria: string | Record<string, unknown>) =>
      remove(await find(entity, { where: typeof criteria === 'string' ? { id: criteria } : criteria })),
    // Nested callbacks share the manager; only the outer DataSource records a commit.
    transaction: async <T>(work: (em: unknown) => Promise<T>): Promise<T> => work(entityManager),
  }
  const timeline: string[] = []
  const moduleRef = await Test.createTestingModule({
    imports: [EventEmitterModule.forRoot()],
    providers: [
      UserService,
      { provide: CommerceInternalClient, useValue: {} },
      OrganizationService,
      OrganizationUserService,
      ApiKeyService,
      NotificationService,
      ...[User, Organization, OrganizationUser, ApiKey, Region].map((entity) => ({
        provide: getRepositoryToken(entity),
        useValue: { manager: entityManager },
      })),
      {
        provide: DataSource,
        useValue: {
          transaction: async (work: (em: unknown) => Promise<unknown>) => {
            const result = await work(entityManager)
            timeline.push('commit')
            return result
          },
        },
      },
      {
        provide: getRedisConnectionToken(),
        useValue: {
          set: async (key: string) => {
            timeline.push(`set ${key}`)
            return 'OK'
          },
          del: async (key: string) => {
            timeline.push(`del ${key}`)
            return 1
          },
          // Membership invalidation bumps the generation and drops the key in one eval;
          // the cache key is its last argument.
          eval: async (_script: string, _numKeys: number, ...keys: string[]) => {
            timeline.push(`eval ${keys[keys.length - 1]}`)
            return 1
          },
        },
      },
      {
        provide: NotificationEmitter,
        useValue: {
          leaveOrganizationRoom: (userId: string, organizationId: string) => {
            timeline.push(`leave ${organizationId}:${userId}`)
          },
        },
      },
      { provide: TypedConfigService, useValue: { getOrThrow: () => false } },
      { provide: RedisLockProvider, useValue: { lock: async () => false } },
      ...[OrganizationRoleService, BoxRepository, BoxService, RegionService, EncryptionService].map((provide) => ({
        provide,
        useValue: {},
      })),
    ],
  }).compile()
  await moduleRef.init()
  return { moduleRef, keys, otherKey, users, memberships, organizations, domains, remainingMember, timeline }
}

describe('review regressions: account deletion', () => {
  it.each([false, true])(
    'revokes every removed membership after commit (shared default: %s)',
    async (sharedDefault) => {
      const state = await createServices(sharedDefault)
      try {
        await state.moduleRef.get(UserService).remove('deleted')

        expect(state.users).toEqual([])
        expect(state.memberships).toEqual([state.remainingMember])
        expect(state.keys).toEqual([state.otherKey])
        expect(state.organizations.map((organization) => organization.id)).toEqual(
          sharedDefault ? ['default', 'invited'] : ['invited'],
        )
        expect(state.domains.map((domain) => domain.organizationId)).toEqual(
          sharedDefault ? ['default', 'invited'] : ['invited'],
        )
        if (sharedDefault) expect(state.remainingMember.role).toBe(OrganizationMemberRole.OWNER)
        expect(state.timeline[0]).toBe('commit')
        expect(state.timeline.slice(1).sort()).toEqual(
          [
            'del api-key:validation:v2:default-deleted',
            'del api-key:validation:v2:invited-deleted',
            // The deleted user's cached profile must not outlive the account.
            'del api-key:user:deleted',
            'eval organization-user:default:deleted',
            'eval organization-user:invited:deleted',
            // A shared default keeps its organization and promotes a remaining
            // member; an unshared one is removed with the account.
            ...(sharedDefault
              ? ['eval organization-user:default:remaining']
              : ['eval organization:default', 'set api-key:org-blocked:default']),
            'leave default:deleted',
            'leave invited:deleted',
            // Revocation tombstones now precede the validation-entry DELs so a
            // fill that raced the delete cannot refill them.
            'set api-key:revoked:default-deleted',
            'set api-key:revoked:invited-deleted',
          ].sort(),
        )
      } finally {
        await state.moduleRef.close()
      }
    },
  )
})
