/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxService } from './box.service'
import { BoxState } from '../enums/box-state.enum'
import { VOLUME_MOUNT_OPTIONS_CAPABILITY } from './runner.service'
import { Context } from '../../common/context/context'
import { ConflictException, ForbiddenException, ServiceUnavailableException } from '@nestjs/common'

describe('BoxService.recover volume mount options', () => {
  it('recovers a stale-lacking row when the live probe supports the capability', async () => {
    // A runner that has upgraded but not yet heartbeated still carries a
    // stored row without the capability. The live probe decides: rejecting
    // on the stored row alone would strand the box in ERROR until the next
    // heartbeat.
    const runner = { id: 'runner-1', apiVersion: '0', capabilities: [] }
    const runnerService = { findOneOrFail: jest.fn().mockResolvedValue(runner) } as any
    const recoverBox = jest.fn().mockResolvedValue(undefined)
    const runnerAdapterFactory = {
      create: jest.fn().mockResolvedValue({
        recoverBox,
        runnerInfo: jest.fn().mockResolvedValue({ capabilities: [VOLUME_MOUNT_OPTIONS_CAPABILITY] }),
      }),
    } as any
    const boxRepository = {
      findOneByIdOrName: jest.fn().mockResolvedValue({
        id: 'box-1',
        state: BoxState.ERROR,
        pending: false,
        runnerId: runner.id,
        volumes: [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }],
      }),
      updateWhere: jest.fn(),
      manager: { query: jest.fn().mockResolvedValue([]) },
    } as any
    const noop = {} as any
    const service = new BoxService(
      boxRepository,
      noop,
      runnerService,
      noop,
      noop,
      { getOrThrow: () => 1 } as any,
      noop,
      { emit: jest.fn() } as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      runnerAdapterFactory,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      { reasonFor: jest.fn() } as any,
      noop,
      noop,
      noop as any,
      noop as any,
    )

    const box = boxRepository.findOneByIdOrName()
    jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(box)
    jest.spyOn(service, 'start').mockResolvedValue(box)

    await expect(service.recover('box-1', { id: 'org-1' } as any, Context.user())).resolves.toBeDefined()
    expect(runnerAdapterFactory.create).toHaveBeenCalledWith(runner)
    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        updateData: expect.objectContaining({ state: BoxState.STOPPED, failureCode: null }),
        whereCondition: { state: BoxState.ERROR },
      }),
    )
    expect(recoverBox).toHaveBeenCalledWith(expect.objectContaining({ id: 'box-1' }))
  })

  it('recovers when the runner advertises the capability', async () => {
    const runner = { id: 'runner-1', apiVersion: '0', capabilities: [VOLUME_MOUNT_OPTIONS_CAPABILITY] }
    const runnerService = { findOneOrFail: jest.fn().mockResolvedValue(runner) } as any
    const recoverBox = jest.fn().mockResolvedValue(undefined)
    const runnerAdapterFactory = {
      create: jest.fn().mockResolvedValue({
        recoverBox,
        runnerInfo: jest.fn().mockResolvedValue({ capabilities: [VOLUME_MOUNT_OPTIONS_CAPABILITY] }),
      }),
    } as any
    const boxRepository = {
      findOneByIdOrName: jest.fn().mockResolvedValue({
        id: 'box-1',
        state: BoxState.ERROR,
        pending: false,
        runnerId: runner.id,
        volumes: [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }],
      }),
      updateWhere: jest.fn().mockResolvedValue({ id: 'box-1' }),
      manager: { query: jest.fn().mockResolvedValue([]) },
    } as any
    const noop = {} as any
    const service = new BoxService(
      boxRepository,
      noop,
      runnerService,
      noop,
      noop,
      { getOrThrow: () => 1 } as any,
      noop,
      { emit: jest.fn() } as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      runnerAdapterFactory,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      { reasonFor: jest.fn() } as any,
      noop,
      noop,
      noop as any,
      noop as any,
    )

    const box = boxRepository.findOneByIdOrName()
    jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(box)
    jest.spyOn(service, 'start').mockResolvedValue(box)

    await expect(service.recover('box-1', { id: 'org-1' } as any, Context.user())).resolves.toBeDefined()
    expect(runnerAdapterFactory.create).toHaveBeenCalledWith(runner)
    expect(recoverBox).toHaveBeenCalledWith(expect.objectContaining({ id: 'box-1' }))
    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        updateData: expect.objectContaining({ state: BoxState.STOPPED }),
      }),
    )
  })

  it('rejects recovery when a stale row advertises capability but the live report does not', async () => {
    const runner = { id: 'runner-1', apiVersion: '0', capabilities: [VOLUME_MOUNT_OPTIONS_CAPABILITY] }
    const runnerService = { findOneOrFail: jest.fn().mockResolvedValue(runner) } as any
    const recoverBox = jest.fn()
    const runnerAdapterFactory = {
      create: jest.fn().mockResolvedValue({
        recoverBox,
        runnerInfo: jest.fn().mockResolvedValue({ capabilities: [] }),
      }),
    } as any
    const boxRepository = {
      findOneByIdOrName: jest.fn().mockResolvedValue({
        id: 'box-1',
        state: BoxState.ERROR,
        pending: false,
        runnerId: runner.id,
        volumes: [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }],
      }),
      updateWhere: jest.fn(),
      manager: { query: jest.fn().mockResolvedValue([]) },
    } as any
    const noop = {} as any
    const service = new BoxService(
      boxRepository,
      noop,
      runnerService,
      noop,
      noop,
      { getOrThrow: () => 1 } as any,
      noop,
      { emit: jest.fn() } as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      runnerAdapterFactory,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      { reasonFor: jest.fn() } as any,
      noop,
      noop,
      noop as any,
      noop as any,
    )
    jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(boxRepository.findOneByIdOrName())

    await expect(service.recover('box-1', { id: 'org-1' } as any, Context.user())).rejects.toThrow(ForbiddenException)
    expect(recoverBox).not.toHaveBeenCalled()
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })

  it('keeps recovery retryable when the live capability probe is unavailable', async () => {
    const runner = { id: 'runner-1', apiVersion: '0', capabilities: [VOLUME_MOUNT_OPTIONS_CAPABILITY] }
    const runnerService = { findOneOrFail: jest.fn().mockResolvedValue(runner) } as any
    const recoverBox = jest.fn()
    const runnerAdapterFactory = {
      create: jest.fn().mockResolvedValue({
        recoverBox,
        runnerInfo: jest.fn().mockRejectedValue(new Error('network unavailable')),
      }),
    } as any
    const boxRepository = {
      findOneByIdOrName: jest.fn().mockResolvedValue({
        id: 'box-1',
        state: BoxState.ERROR,
        pending: false,
        runnerId: runner.id,
        volumes: [{ volumeId: 'volume-1', mountPath: '/data', readOnly: true }],
      }),
      updateWhere: jest.fn(),
      manager: { query: jest.fn().mockResolvedValue([]) },
    } as any
    const noop = {} as any
    const service = new BoxService(
      boxRepository,
      noop,
      runnerService,
      noop,
      noop,
      { getOrThrow: () => 1 } as any,
      noop,
      { emit: jest.fn() } as any,
      { assertOrganizationIsNotSuspended: jest.fn() } as any,
      runnerAdapterFactory,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      noop,
      { reasonFor: jest.fn() } as any,
      noop,
      noop,
      noop as any,
      noop as any,
    )
    jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(boxRepository.findOneByIdOrName())

    await expect(service.recover('box-1', { id: 'org-1' } as any, Context.user())).rejects.toThrow(
      ServiceUnavailableException,
    )
    expect(recoverBox).not.toHaveBeenCalled()
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })
})

describe('BoxService.recover for a Box with a personal sign-in', () => {
  const recovering = (members: number) => {
    const recoverBox = jest.fn().mockResolvedValue(undefined)
    const stopBox = jest.fn().mockResolvedValue(undefined)
    const box = { id: 'box-1', organizationId: 'org-1', state: BoxState.ERROR, runnerId: 'runner-1', volumes: [] }
    const query = jest.fn(async (sql: string) => {
      if (sql.includes('FROM agent_terminal')) return [{}]
      return sql.includes('FROM organization_user') ? Array(members).fill({}) : []
    })
    const parts = Array(25).fill({})
    parts[0] = { updateWhere: jest.fn().mockResolvedValue(box), manager: { query } }
    parts[2] = { findOneOrFail: jest.fn().mockResolvedValue({ id: 'runner-1', apiVersion: '0' }) }
    parts[8] = { assertOrganizationIsNotSuspended: jest.fn() }
    parts[9] = { create: jest.fn().mockResolvedValue({ recoverBox, stopBox }) }
    const service = new BoxService(...(parts as ConstructorParameters<typeof BoxService>))
    const find = jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(box as any)
    const start = jest.spyOn(service, 'start').mockResolvedValue(box as any)
    const recover = () => service.recover('box-1', { id: 'org-1' } as any, Context.user())
    return { box, find, start, recover, recoverBox, stopBox }
  }

  it.each([
    ['refuses while somebody else is in the organization', 2],
    ['recovers for its only member', 1],
  ])('%s', async (_, members) => {
    const { recover, recoverBox, stopBox } = recovering(members)
    const recovery = recover()
    if (members > 1) await expect(recovery).rejects.toMatchObject({ status: 409 })
    else await expect(recovery).resolves.toBeDefined()
    expect(recoverBox).toHaveBeenCalledTimes(members > 1 ? 0 : 1)
    expect(stopBox).not.toHaveBeenCalled()
  })

  it.each([
    ['stops it on the Runner when somebody joined meanwhile', 'stopped', 1],
    ['leaves it to a start that came first', 'started', 0],
  ])('%s', async (_, desiredState, stops) => {
    const { box, find, start, recover, stopBox } = recovering(1)
    const refused = new ConflictException('refused')
    start.mockImplementation(async () => {
      find.mockResolvedValue({ ...box, state: BoxState.STOPPED, desiredState } as any)
      throw refused
    })
    stopBox.mockRejectedValue(new Error('the Runner is away'))
    await expect(recover()).rejects.toBe(refused)
    expect(stopBox.mock.calls).toEqual(Array(stops).fill(['box-1']))
  })
})
