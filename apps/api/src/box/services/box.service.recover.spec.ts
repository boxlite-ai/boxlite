/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxService } from './box.service'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { VOLUME_MOUNT_OPTIONS_CAPABILITY } from './runner.service'
import { Context } from '../../common/context/context'
import { ForbiddenException, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { Organization } from '../../organization/entities/organization.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'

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
    )
    jest.spyOn(service, 'findOneByIdOrName').mockResolvedValue(boxRepository.findOneByIdOrName())

    await expect(service.recover('box-1', { id: 'org-1' } as any, Context.user())).rejects.toThrow(
      ServiceUnavailableException,
    )
    expect(recoverBox).not.toHaveBeenCalled()
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })
})

it.each([
  ['recovers', (service: BoxService) => service.recover('gone', { id: 'org-1' } as Organization, Context.user())],
  ['changes inbound access of', (service: BoxService) => service.updateInboundEnabled('gone', true, 'org-1')],
  [
    'changes outbound rules of',
    (service: BoxService) => service.setOutboundNetwork('gone', { mode: 'enabled', allow_net: [] }, 'org-1'),
  ],
  ['wakes', (service: BoxService) => service.ensureStartedForProxy('gone', { id: 'org-1' } as Organization)],
  ['gives the tunnel address of', (service: BoxService) => service.getNetworkTunnelUrl('gone', 'org-1', 3000)],
])('never %s a Box that is only named like the ID', async (_, act) => {
  const named = {
    id: 'other',
    name: 'gone',
    organizationId: 'org-1',
    state: BoxState.ERROR,
    runnerId: 'runner-1',
    creationAdmission: BoxCreationAdmission.ADMITTED,
  }
  const service: BoxService = Object.assign(Object.create(BoxService.prototype), {
    boxRepository: {
      findOne: async ({ where }: { where: { name?: string } }) => (where.name === named.name ? named : null),
      update: async () => named,
      replaceOutbound: async () => named,
    },
    organizationService: { assertOrganizationIsNotSuspended: () => undefined },
    configService: { getOrThrow: () => 'proxy.test' },
    regionService: { findOne: async () => null },
    runnerService: { findOneOrFail: async () => ({ apiVersion: '2' }) },
  })
  await expect(act(service)).rejects.toThrow('Box with ID or name gone not found')
})

it('never starts a Box that is only named like the one it recovered', async () => {
  const common = { organizationId: 'org-1', runnerId: 'runner-1', creationAdmission: BoxCreationAdmission.ADMITTED }
  const checked = { ...common, id: 'gone', name: 'web', state: BoxState.ERROR }
  const started = { state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED }
  const named = { ...common, ...started, id: 'other', name: 'gone' }
  let deleted = false
  const service: BoxService = Object.assign(Object.create(BoxService.prototype), {
    boxRepository: {
      findOne: async ({ where }: { where: { id?: string; name?: string } }) =>
        where.id === checked.id && !deleted ? checked : where.name === named.name ? named : null,
      updateWhere: async () => {
        deleted = true
      },
    },
    runnerService: { findOneOrFail: async () => ({ apiVersion: '0' }) },
    runnerAdapterFactory: { create: async () => ({ recoverBox: async () => undefined }) },
    regionService: { findOne: async () => ({}) },
  })
  await expect(service.recover('gone', { id: 'org-1' } as Organization, Context.user())).rejects.toThrow(
    NotFoundException,
  )
  expect(deleted).toBe(true)
})
