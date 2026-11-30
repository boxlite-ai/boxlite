/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteBoxController } from './boxlite-box.controller'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxCreationLimitExceededError } from '../box/errors/box-creation-limit.error'
import { Context } from '../common/context/context'
import { plainToInstance } from 'class-transformer'
import { HttpException } from '@nestjs/common'
import { CreateBoxDto } from './dto/create-box.dto'

const organization = { id: '11111111-1111-4111-8111-111111111111' }
const authContext = { organization, organizationId: organization.id, userId: 'authenticated-user' }
const startedBox = {
  id: 'box-1',
  organizationId: organization.id,
  name: 'box-1',
  state: BoxState.STARTED,
  image: 'boxlite/base',
  cpu: 1,
  memory: 1,
  labels: {},
}

function makeController() {
  const boxService = {
    create: jest.fn().mockResolvedValue(startedBox),
    findOneByIdOrName: jest.fn().mockResolvedValue(startedBox),
    getBoxNetworkProjections: jest.fn().mockResolvedValue([]),
    start: jest.fn().mockResolvedValue(startedBox),
    stop: jest.fn().mockResolvedValue({ id: 'box-1' }),
    toBoxDto: jest.fn().mockResolvedValue(startedBox),
  }
  const boxStateWaiter = { waitForStarted: jest.fn() }
  const commerceBoxLimitService = { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(3) }
  const controller = new BoxliteBoxController(
    boxService as never,
    boxStateWaiter as never,
    commerceBoxLimitService as never,
    {} as never,
    {} as never,
  )
  return { controller, boxService, boxStateWaiter, commerceBoxLimitService }
}

describe('BoxliteBoxController creation limit', () => {
  it('keeps the allocated Box ID when complete outbound startup returns unsupported', async () => {
    const { controller, boxService, boxStateWaiter } = makeController()
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING })
    boxStateWaiter.waitForStarted.mockRejectedValue(
      new HttpException({ code: 'unsupported', message: 'Runner refused policy' }, 501),
    )
    const dto = plainToInstance(CreateBoxDto, {
      image: 'boxlite/base',
      network: { outbound: { mode: 'enabled', deny_net: [] } },
    })

    await expect(controller.createBox(authContext as never, dto, Context.user())).rejects.toMatchObject({
      status: 501,
      response: { code: 'unsupported', creation_effect: 'allocated', boxId: 'box-1' },
    })
    expect(boxService.create).toHaveBeenCalledWith(expect.anything(), organization, expect.anything(), {
      maxCreatedBoxesPromise: expect.any(Promise),
      createdBy: authContext.userId,
      onStarted: undefined,
      completeOutbound: { mode: 'enabled', allow_net: [], deny_net: [] },
    })
    await expect(boxService.create.mock.calls[0][3].maxCreatedBoxesPromise).resolves.toBe(3)
    expect(boxStateWaiter.waitForStarted).toHaveBeenCalledWith(
      'box-1',
      organization.id,
      30,
      undefined,
      { id: 'box-1', state: BoxState.CREATING, errorReason: undefined },
      true,
    )
  })

  it('resolves the organization limit and passes it only to create', async () => {
    const { controller, boxService, boxStateWaiter, commerceBoxLimitService } = makeController()

    const response = await controller.createBox(
      authContext as never,
      { image: 'boxlite/base' } as never,
      Context.user(),
    )

    expect(commerceBoxLimitService.resolveMaxCreatedBoxes).toHaveBeenCalledWith(organization.id)
    expect(boxService.create).toHaveBeenCalledWith(
      expect.objectContaining({ image: 'boxlite/base' }),
      organization,
      expect.anything(),
      { maxCreatedBoxesPromise: expect.any(Promise), createdBy: authContext.userId },
    )
    await expect(boxService.create.mock.calls[0][3].maxCreatedBoxesPromise).resolves.toBe(3)
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
    expect(response).toEqual(expect.objectContaining({ box_id: 'box-1', status: 'running' }))

    await controller.startBox(authContext as never, 'box-1', Context.user())
    await controller.stopBox(authContext as never, 'box-1', Context.user())
    expect(commerceBoxLimitService.resolveMaxCreatedBoxes).toHaveBeenCalledTimes(1)
  })

  it('does not persist or wait for startup when Commerce admission fails', async () => {
    const { controller, boxService, boxStateWaiter, commerceBoxLimitService } = makeController()
    commerceBoxLimitService.resolveMaxCreatedBoxes.mockRejectedValue(new Error('commerce unavailable'))
    // The real create awaits the admission promise alongside its other reads and
    // throws before inserting; the mock mirrors that contract.
    boxService.create.mockImplementation(async (_dto, _organization, _ctx, options) => {
      await options.maxCreatedBoxesPromise
      return startedBox
    })

    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toThrow(
      'commerce unavailable',
    )
    expect(boxService.create).toHaveBeenCalledTimes(1)
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
  })

  it('does not wait for startup when the repository rejects at the limit', async () => {
    const { controller, boxService, boxStateWaiter } = makeController()
    boxService.create.mockRejectedValue(new BoxCreationLimitExceededError(3, 3))

    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toBeInstanceOf(
      BoxCreationLimitExceededError,
    )
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
  })
})
