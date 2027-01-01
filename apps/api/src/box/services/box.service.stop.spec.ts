/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ConflictException } from '@nestjs/common'
import { BoxService } from './box.service'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { Context } from '../../common/context/context'
import { hasNoEffect } from '../../common/replay-no-effect'
import { BoxReadinessError } from '../errors/box-readiness.error'

type StopDeps = {
  findOneByIdOrName: jest.Mock
  findOne: jest.Mock
  boxRepository: { updateWhere: jest.Mock }
  eventEmitter: { emit: jest.Mock }
  logger: Record<'log' | 'warn' | 'error' | 'debug', jest.Mock>
}

// BoxService.stop touches only these collaborators before it dispatches.
function makeService(box: object) {
  const deps: StopDeps = {
    findOneByIdOrName: jest.fn().mockResolvedValue(box),
    findOne: jest.fn().mockResolvedValue(box),
    boxRepository: { updateWhere: jest.fn().mockResolvedValue(box) },
    eventEmitter: { emit: jest.fn() },
    logger: { log: jest.fn(), warn: jest.fn(), error: jest.fn(), debug: jest.fn() },
  }
  const service = Object.create(BoxService.prototype) as BoxService
  Object.assign(service, deps)
  return { service, ...deps }
}

const base = {
  id: 'box-1',
  organizationId: 'org-1',
  runnerId: 'runner-1',
  state: BoxState.STARTED,
  desiredState: BoxDesiredState.STARTED,
  pending: false,
}

describe('BoxService.stop', () => {
  it('answers a stop of an already stopped Box without another job or event', async () => {
    const stopped = { ...base, state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED }
    const { service, boxRepository, eventEmitter } = makeService(stopped)

    await expect(service.stop('box-1', 'org-1', Context.user(), undefined, 'id')).resolves.toEqual(stopped)
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  // Each refusal happens before the single write and the single event, so the
  // same Idempotency-Key may be retried once the Box has moved on.
  it.each([
    ['still creating', { ...base, state: BoxState.CREATING, desiredState: BoxDesiredState.STARTED, pending: true }],
    ['starting', { ...base, state: BoxState.STOPPED, desiredState: BoxDesiredState.STARTED, pending: true }],
    ['stopping', { ...base, desiredState: BoxDesiredState.STOPPED, pending: true }],
    ['busy', { ...base, pending: true }],
    ['archived', { ...base, state: BoxState.ARCHIVED }],
    ['failed on the way to another state', { ...base, state: BoxState.ERROR, desiredState: BoxDesiredState.STARTED }],
  ])('rejects a Box that is %s with a retryable 409 and no write', async (_, box) => {
    const { service, boxRepository, eventEmitter } = makeService(box)
    const error = await service.stop('box-1', 'org-1', Context.user(), undefined, 'id').catch((e) => e)
    expect(error).toBeInstanceOf(ConflictException)
    expect(hasNoEffect(error)).toBe(true)
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('keeps the unconfirmed answer for a Box whose own stop failed', async () => {
    const { service, boxRepository } = makeService({
      ...base,
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STOPPED,
      errorReason: 'Job timed out',
    })
    const error = await service.stop('box-1', 'org-1', Context.user(), undefined, 'id').catch((e) => e)
    expect(error).toBeInstanceOf(BoxReadinessError)
    expect(hasNoEffect(error)).toBe(false)
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })

  it('dispatches exactly one stop job for a running Box', async () => {
    const { service, boxRepository, eventEmitter } = makeService(base)
    await service.stop('box-1', 'org-1', Context.user(), undefined, 'id')
    expect(boxRepository.updateWhere).toHaveBeenCalledTimes(1)
    expect(eventEmitter.emit).toHaveBeenCalledTimes(1)
  })
})
