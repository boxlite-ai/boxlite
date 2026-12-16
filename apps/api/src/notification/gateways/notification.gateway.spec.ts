/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('uuid', () => ({
  v4: jest.fn(() => 'mock-uuid'),
  validate: jest.fn(() => true),
}))

import { Logger } from '@nestjs/common'
import { ConfigService } from '@nestjs/config'
import Redis from 'ioredis'
import { TypedConfigService } from '../../config/typed-config.service'
import type { Server, Socket } from 'socket.io'
import { NotificationGateway } from './notification.gateway'
import { SOCKET_IO_REDIS_CLIENT_OPTIONS } from './socket-io-redis-options'
import { NotificationRedisEmitter } from '../emitters/notification-redis.emitter'
import { NotificationService } from '../services/notification.service'
import { OrganizationUserRemovedEvent } from '../../organization/events/organization-user-removed.event'
import { SystemRole } from '../../user/enums/system-role.enum'

type Middleware = (socket: Socket, next: (error?: Error) => void) => Promise<void>

function connect(options: {
  jwtPayload?: Record<string, unknown>
  apiKeyContext?: Record<string, unknown>
  queryOrganizationId?: string
  memberships: Array<[string, string]>
  membershipLookupError?: Error
}) {
  const organizationUserService = {
    exists: jest.fn(async (organizationId: string, userId: string) => {
      if (options.membershipLookupError) throw options.membershipLookupError
      return options.memberships.some(([org, user]) => org === organizationId && user === userId)
    }),
  }
  const jwtStrategy = {
    verifyToken: jest.fn(async () => {
      if (!options.jwtPayload) throw new Error('not a JWT')
      return options.jwtPayload
    }),
  }
  const apiKeyStrategy = { validate: jest.fn(async () => options.apiKeyContext ?? null) }
  const gateway = new NotificationGateway(
    jwtStrategy as never,
    apiKeyStrategy as never,
    organizationUserService as never,
    {} as never,
    { findOne: jest.fn(async (id: string) => ({ id })) } as never,
  )

  let middleware: Middleware | undefined
  gateway.afterInit({ use: (fn: Middleware) => (middleware = fn) } as unknown as Server)

  const joined: string[] = []
  const socket = {
    handshake: { auth: { token: 'token' }, query: { organizationId: options.queryOrganizationId } },
    join: jest.fn(async (room: string) => {
      joined.push(room)
    }),
  } as unknown as Socket
  const next = jest.fn()
  const run = () => {
    if (!middleware) throw new Error('afterInit did not register the connection middleware')
    return middleware(socket, next)
  }
  return { run, joined, next }
}

describe('NotificationGateway connection rooms', () => {
  it('does not put a JWT user into an organization room they are not a member of', async () => {
    const socket = connect({ jwtPayload: { sub: 'user-2' }, queryOrganizationId: 'org-1', memberships: [] })

    await socket.run()

    expect(socket.joined).toEqual(['user-2'])
    expect(socket.next).toHaveBeenCalledWith()
  })

  it('puts a JWT member into the organization room they asked for', async () => {
    const socket = connect({
      jwtPayload: { sub: 'user-1' },
      queryOrganizationId: 'org-1',
      memberships: [['org-1', 'user-1']],
    })

    await socket.run()

    expect(socket.joined).toEqual(['user-1', 'org-1'])
  })

  it("checks an OKTA token's uid, not its sub, against the membership", async () => {
    const socket = connect({
      jwtPayload: { sub: 'user@example.com', cid: 'client', uid: 'user-1' },
      queryOrganizationId: 'org-1',
      memberships: [['org-1', 'user-1']],
    })

    await socket.run()

    expect(socket.joined).toEqual(['user-1', 'org-1'])
  })

  it("does not put an API key into its organization's room once its user is no longer a member", async () => {
    const socket = connect({
      apiKeyContext: { userId: 'user-2', role: SystemRole.USER, email: 'u@example.com', organizationId: 'org-1' },
      memberships: [],
    })

    await socket.run()

    expect(socket.joined).toEqual(['user-2'])
  })

  it('keeps a JWT member connected in its user room when the membership lookup fails', async () => {
    const socket = connect({
      jwtPayload: { sub: 'user-1' },
      queryOrganizationId: 'org-1',
      memberships: [['org-1', 'user-1']],
      membershipLookupError: new Error('Connection terminated'),
    })

    await socket.run()

    expect(socket.joined).toEqual(['user-1'])
    expect(socket.next).toHaveBeenCalledWith()
  })

  it('keeps a JWT connection that names no organization in its user room only', async () => {
    const socket = connect({ jwtPayload: { sub: 'user-1' }, memberships: [['org-1', 'user-1']] })

    await socket.run()

    expect(socket.joined).toEqual(['user-1'])
    expect(socket.next).toHaveBeenCalledWith()
  })
})

describe('Socket.IO Redis connections', () => {
  it.each([
    ['gateway', 2],
    ['emitter', 1],
  ])('leaves command timeouts disabled for the %s clients', (transport, count) => {
    const config = new TypedConfigService(new ConfigService({ redis: { host: 'localhost', port: 6379 } }))
    const redis = new Redis(config.getRedisConfig({ lazyConnect: true }))
    const duplicate = jest.spyOn(Redis.prototype, 'duplicate')
    try {
      if (transport === 'gateway') {
        const gateway = new NotificationGateway({} as never, {} as never, {} as never, redis, {} as never)
        gateway.server = { adapter: jest.fn() } as unknown as Server
        gateway.onModuleInit()
      } else {
        new NotificationRedisEmitter(redis).onModuleInit()
      }

      expect(duplicate).toHaveBeenCalledTimes(count)
      for (const { value } of duplicate.mock.results) {
        expect(value.options.commandTimeout).toBeUndefined()
      }
    } finally {
      for (const { type, value } of duplicate.mock.results) {
        if (type === 'return') value.disconnect()
      }
      duplicate.mockRestore()
      redis.disconnect()
    }
  })
})

describe('NotificationGateway eviction', () => {
  it("takes every socket of the user out of the organization's room", () => {
    const socketsLeave = jest.fn()
    const serverIn = jest.fn(() => ({ socketsLeave }))
    const gateway = new NotificationGateway({} as never, {} as never, {} as never, {} as never, {} as never)
    gateway.server = { in: serverIn } as unknown as Server

    gateway.leaveOrganizationRoom('user-2', 'org-1')

    expect(serverIn).toHaveBeenCalledWith('user-2')
    expect(socketsLeave).toHaveBeenCalledWith('org-1')
  })
})

describe('NotificationService on member removal', () => {
  it("takes the removed user's sockets out of the organization room only after the removal commits", async () => {
    const notificationEmitter = { leaveOrganizationRoom: jest.fn() }
    const service = new NotificationService(notificationEmitter as never, {} as never, {} as never, {} as never)
    const event = new OrganizationUserRemovedEvent({} as never, 'org-1', 'user-2')

    await service.handleOrganizationUserRemoved(event)
    expect(notificationEmitter.leaveOrganizationRoom).not.toHaveBeenCalled()

    await event.runAfterCommitTasks()
    expect(notificationEmitter.leaveOrganizationRoom).toHaveBeenCalledWith('user-2', 'org-1')
  })

  // The removal has already committed, so a failed eviction must not fail the request.
  it('does not fail the removal when the eviction throws', async () => {
    const notificationEmitter = {
      leaveOrganizationRoom: jest.fn(() => {
        throw new Error('redis unavailable')
      }),
    }
    const service = new NotificationService(notificationEmitter as never, {} as never, {} as never, {} as never)
    const event = new OrganizationUserRemovedEvent({} as never, 'org-1', 'user-2')
    jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)

    await service.handleOrganizationUserRemoved(event)

    await expect(event.runAfterCommitTasks()).resolves.toBeUndefined()
    expect(notificationEmitter.leaveOrganizationRoom).toHaveBeenCalledWith('user-2', 'org-1')
  })
})

describe('NotificationGateway redis connection management', () => {
  it('creates pub/sub duplicates with retries disabled and error handlers', () => {
    const clients: Array<{ overrides: Record<string, unknown> | undefined; client: any }> = []
    const redis = {
      duplicate: jest.fn((overrides?: Record<string, unknown>) => {
        const client: any = new (require('events').EventEmitter)()
        client.duplicate = jest.fn((subOverrides?: Record<string, unknown>) => {
          const subClientMock: any = new (require('events').EventEmitter)()
          clients.push({ overrides: subOverrides, client: subClientMock })
          return subClientMock
        })
        clients.push({ overrides, client })
        return client
      }),
    } as any
    const gateway = new NotificationGateway({} as never, {} as never, {} as never, redis, {} as never)
    gateway.afterInit({ use: jest.fn() } as unknown as Server)
    ;(gateway as any).server = { adapter: jest.fn() }

    expect(() => gateway.onModuleInit()).not.toThrow()
    expect(clients).toHaveLength(2)
    // The pub client is created with the shared override set exactly — retries
    // disabled AND auto-pipelining off, the pair that keeps fire-and-forget
    // publishes rejection-free; the sub client inherits it through the
    // no-override duplicate.
    expect(clients[0].overrides).toEqual(SOCKET_IO_REDIS_CLIENT_OPTIONS)
    expect(clients[0].overrides).toMatchObject({ maxRetriesPerRequest: null, enableAutoPipelining: false })
    expect(clients[1].overrides).toBeUndefined()
    for (const entry of clients) {
      expect(entry.client.listenerCount('error')).toBeGreaterThan(0)
    }
  })
})
