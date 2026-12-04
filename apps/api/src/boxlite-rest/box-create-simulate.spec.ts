/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Reflector } from '@nestjs/core'
import { AUDIT_CONTEXT_KEY } from '../audit/decorators/audit.decorator'
import { BoxService } from '../box/services/box.service'
import { Context } from '../common/context/context'
import { BoxliteBoxController } from './boxlite-box.controller'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { withCommerceOrganizationPlanScope } from '../common/utils/commerce-organization-plan.util'

jest.mock('../common/utils/commerce-organization-plan.util', () => ({
  withCommerceOrganizationPlanScope: jest.fn((operation: () => unknown) => operation()),
}))

const organization = {
  id: 'org-1',
  boxLimitedNetworkEgress: false,
  maxCpuPerBox: 4,
  maxMemoryPerBox: 8,
  maxDiskPerBox: 10,
}
const authContext = { organization, organizationId: organization.id, userId: 'user-1' }

function makeController() {
  const boxService = {
    create: jest.fn(),
    simulateCreate: jest.fn().mockResolvedValue(undefined),
  }
  const boxStateWaiter = { waitForStarted: jest.fn() }
  const commerce = {
    resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(8),
  }
  const checkpointRecover = { createBox: jest.fn() }
  const hostForStat = { get: jest.fn().mockResolvedValue('203.0.113.10') }
  const controller = new (BoxliteBoxController as any)(
    boxService,
    boxStateWaiter,
    commerce,
    checkpointRecover,
    {},
    hostForStat,
  ) as BoxliteBoxController
  return { controller, boxService, boxStateWaiter, commerce, checkpointRecover, hostForStat }
}

function expectedResponse(emtpyExec: boolean) {
  return {
    emtpy_exec: emtpyExec,
    latency_us: expect.any(Number),
    host_for_stat: '203.0.113.10',
  }
}

describe('Box create simulation', () => {
  beforeEach(() => jest.mocked(withCommerceOrganizationPlanScope).mockClear())

  it('runs only the read-oriented create dependencies by default', async () => {
    const { controller, boxService, boxStateWaiter, commerce, checkpointRecover } = makeController()

    const response = await (controller as any).createSimulate(authContext, { image: 'base' }, Context.user())
    expect(response).toEqual(expectedResponse(false))
    expect(Number.isInteger(response.latency_us)).toBe(true)
    expect(response.latency_us).toBeGreaterThanOrEqual(0)
    expect(withCommerceOrganizationPlanScope).toHaveBeenCalledTimes(1)

    expect(commerce.resolveMaxCreatedBoxes).toHaveBeenCalledWith(organization.id)
    expect(boxService.simulateCreate).toHaveBeenCalledWith(expect.objectContaining({ image: 'base' }), organization)
    expect(boxService.create).not.toHaveBeenCalled()
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
    expect(checkpointRecover.createBox).not.toHaveBeenCalled()
  })

  it('returns at the handler boundary without simulation work when empty execution is enabled', async () => {
    const { controller, boxService, boxStateWaiter, commerce, checkpointRecover } = makeController()

    await expect(
      (controller as any).createSimulate(authContext, { emtpy_exec: true }, Context.user()),
    ).resolves.toEqual(expectedResponse(true))
    expect(withCommerceOrganizationPlanScope).not.toHaveBeenCalled()
    expect(commerce.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    expect(boxService.simulateCreate).not.toHaveBeenCalled()
    expect(boxService.create).not.toHaveBeenCalled()
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
    expect(checkpointRecover.createBox).not.toHaveBeenCalled()
  })

  it('does not let Box write permission read attachable volumes without volume permission', async () => {
    const { controller, boxService, commerce } = makeController()
    const keyContext = {
      ...authContext,
      role: 'user',
      organizationUser: { role: 'owner', assignedRoles: [] },
      apiKey: { permissions: [OrganizationResourcePermission.WRITE_BOXES] },
    }

    await expect(
      (controller as any).createSimulate(keyContext, {
        image: 'base',
        volumes: [{ managed_volume: 'vol-1', guest_path: '/data' }],
      }),
    ).rejects.toThrow(/Attaching a volume requires/)

    expect(commerce.resolveMaxCreatedBoxes).not.toHaveBeenCalled()
    expect(boxService.simulateCreate).not.toHaveBeenCalled()
  })

  it('does not register mutation auditing', () => {
    const handler = (BoxliteBoxController.prototype as any).createSimulate
    expect(handler).toEqual(expect.any(Function))
    expect(new Reflector().get(AUDIT_CONTEXT_KEY, handler)).toBeUndefined()
  })
})

describe('BoxService create simulation', () => {
  it('executes read stages without claiming, storing, persisting, notifying or waiting', async () => {
    const boxRepository = { insert: jest.fn() }
    const warmPoolService = { fetchWarmPoolBox: jest.fn() }
    const secretServerClient = { storeBoxSecrets: jest.fn() }
    const imageAdmissionService = { assert: jest.fn().mockResolvedValue(undefined), spendColdPullBudget: jest.fn() }
    const imageResolverService = {
      resolve: jest.fn().mockResolvedValue({ ref: 'boxlite/base', isOrgOwned: false }),
    }
    const organizationService = {
      isNestedVirtualizationEnabled: jest.fn().mockResolvedValue(false),
      assertOrganizationIsNotSuspended: jest.fn(),
    }
    const organizationBoxLimits = {
      resolve: jest.fn().mockResolvedValue({
        maxCpuPerBox: 4,
        maxMemoryPerBox: 8,
        maxDiskPerBox: 10,
      }),
    }
    const redis = { exists: jest.fn().mockResolvedValue(0), set: jest.fn() }
    const runnerService = { getRandomAvailableRunner: jest.fn().mockResolvedValue({ id: 'runner-1' }) }
    const eventEmitter = { emit: jest.fn(), emitAsync: jest.fn() }
    const service = Object.create(BoxService.prototype) as BoxService
    Object.assign(service as any, {
      boxRepository,
      warmPoolService,
      secretServerClient,
      imageAdmissionService,
      imageResolverService,
      organizationService,
      organizationBoxLimits,
      redis,
      runnerService,
      eventEmitter,
      getValidatedOrDefaultRegion: jest.fn().mockResolvedValue({ id: 'region-1' }),
      getValidatedOrDefaultClass: jest.fn().mockReturnValue('small'),
    })

    await expect((service as any).simulateCreate({ image: 'base' }, organization)).resolves.toBeUndefined()

    expect(organizationService.isNestedVirtualizationEnabled).toHaveBeenCalledWith(organization.id)
    expect(organizationBoxLimits.resolve).toHaveBeenCalled()
    expect(imageAdmissionService.assert).toHaveBeenCalled()
    expect(imageResolverService.resolve).toHaveBeenCalled()
    expect(redis.exists).toHaveBeenCalledWith('warm-pool:skip:boxlite/base')
    expect(runnerService.getRandomAvailableRunner).toHaveBeenCalledWith({ regions: ['region-1'], boxClass: 'small' })
    expect(warmPoolService.fetchWarmPoolBox).not.toHaveBeenCalled()
    expect(secretServerClient.storeBoxSecrets).not.toHaveBeenCalled()
    expect(imageAdmissionService.spendColdPullBudget).not.toHaveBeenCalled()
    expect(boxRepository.insert).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
    expect(eventEmitter.emitAsync).not.toHaveBeenCalled()
    expect(redis.set).not.toHaveBeenCalled()
  })
})
