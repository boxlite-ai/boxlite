/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { UserEvents } from './constants/user-events.constant'
import { User } from './user.entity'
import { UserEmailVerifiedEvent } from './events/user-email-verified.event'
import { UserService } from './user.service'

describe('UserService email verification event', () => {
  function makeService() {
    const user = Object.assign(new User(), { id: 'user-1', emailVerified: false })
    const userRepository = { findOne: jest.fn().mockResolvedValue(user), save: jest.fn().mockResolvedValue(user) }
    const entityManager = { save: jest.fn().mockResolvedValue(user) }
    let emitted: UserEmailVerifiedEvent | undefined
    const dataSource = {
      transaction: jest.fn(async (work: (manager: unknown) => Promise<unknown>) => work(entityManager)),
    }
    // Stands in for the organization listener, which defers its cache invalidation.
    let deferred: jest.Mock
    const eventEmitter = {
      emitAsync: jest.fn(async (type: string, event: UserEmailVerifiedEvent) => {
        if (type !== UserEvents.EMAIL_VERIFIED) return []
        emitted = event
        deferred = jest.fn().mockResolvedValue(undefined)
        event.afterCommit(deferred)
        return []
      }),
    }
    const commerce = {}
    const service = new UserService(
      userRepository as never,
      eventEmitter as never,
      dataSource as never,
      commerce as never,
    )
    return {
      service,
      userRepository,
      dataSource,
      entityManager,
      eventEmitter,
      deferred: () => deferred,
      emitted: () => emitted,
    }
  }

  it("runs the listeners' after-commit work only once the verification transaction has committed", async () => {
    const state = makeService()

    await state.service.update('user-1', { emailVerified: true } as never)

    expect(state.emitted()).toBeInstanceOf(UserEmailVerifiedEvent)
    expect(state.emitted()?.userId).toBe('user-1')
    // Listeners write through the transaction's own manager.
    expect(state.emitted()?.entityManager).toBe(state.entityManager)
    expect(state.dataSource.transaction).toHaveBeenCalledTimes(1)
    expect(state.deferred()).toHaveBeenCalledTimes(1)
  })

  it('emits nothing when the email-verified flag is not part of the update', async () => {
    const state = makeService()

    await state.service.update('user-1', { name: 'Renamed' } as never)

    expect(state.dataSource.transaction).not.toHaveBeenCalled()
    expect(state.eventEmitter.emitAsync).not.toHaveBeenCalled()
  })
})
