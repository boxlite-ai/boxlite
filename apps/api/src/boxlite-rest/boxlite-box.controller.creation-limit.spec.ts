/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteBoxController } from './boxlite-box.controller'
import { ConflictException, HttpException, RequestTimeoutException } from '@nestjs/common'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { BoxCreationLimitExceededError } from '../box/errors/box-creation-limit.error'
import { BoxConflictError } from '../box/errors/box-conflict.error'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxService } from '../box/services/box.service'
import { Context } from '../common/context/context'
import { BoxReadinessError } from '../box/errors/box-readiness.error'
import { plainToInstance } from 'class-transformer'
import { CreateBoxDto } from './dto/create-box.dto'

const organization = { id: '11111111-1111-4111-8111-111111111111' }
const authContext = { organization, organizationId: organization.id, userId: 'authenticated-user' }
const startedBox = {
  id: 'box-1',
  organizationId: organization.id,
  name: 'box-1',
  state: BoxState.STARTED,
  creationAdmission: BoxCreationAdmission.ADMITTED,
  image: 'boxlite/base',
  cpu: 1,
  memory: 1,
  labels: {},
}

function makeController(speculativeAdmission?: any) {
  const boxService = {
    create: jest.fn().mockResolvedValue(startedBox),
    findOneByIdOrName: jest.fn().mockResolvedValue(startedBox),
    getBoxNetworkProjections: jest.fn().mockResolvedValue([]),
    start: jest.fn().mockResolvedValue(startedBox),
    stop: jest.fn().mockResolvedValue({ id: 'box-1' }),
    toBoxDto: jest.fn().mockResolvedValue(startedBox),
    // The real method: a pure creationAdmission check, so the stub needs no
    // behavior of its own and the 409 below is the gate's actual contract.
    assertCommerciallyAdmitted: BoxService.prototype.assertCommerciallyAdmitted,
  }
  const boxStateWaiter = { waitForStarted: jest.fn() }
  const commerceBoxLimitService = { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(3) }
  const controller = new BoxliteBoxController(
    boxService as never,
    boxStateWaiter as never,
    commerceBoxLimitService as never,
    {} as never,
    {} as never,
    { get: () => false } as never,
    speculativeAdmission,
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
      undefined,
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

  it('refuses the in-progress fast path for a box that has not cleared admission', async () => {
    const { controller, boxService, boxStateWaiter } = makeController()
    // A freshly persisted speculative Box sits in exactly the states the fast
    // path waits on — waiting would serve it (201) before admission resolved.
    boxService.findOneByIdOrName.mockResolvedValue({
      ...startedBox,
      state: BoxState.STARTING,
      desiredState: BoxDesiredState.STARTED,
      creationAdmission: BoxCreationAdmission.PENDING,
    })

    await expect(controller.startBox(authContext as never, 'box-1', Context.user())).rejects.toBeInstanceOf(
      ConflictException,
    )
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
    expect(boxService.start).not.toHaveBeenCalled()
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

  it('dispatches speculative creation before commercial admission finishes', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    let admit!: (value: unknown) => void
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn().mockReturnValue(new Promise((resolve) => (admit = resolve))),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService } = makeController(speculativeAdmission)
    let settled = false

    const response = controller.createBox(authContext as never, { image: 'boxlite/base' } as never, Context.user())
    void response.finally(() => {
      settled = true
    })
    await new Promise(setImmediate)

    expect(boxService.create).toHaveBeenCalledWith(
      expect.anything(),
      organization,
      expect.anything(),
      expect.objectContaining({ speculativeAdmission: work }),
    )
    expect(speculativeAdmission.finalize).toHaveBeenCalled()
    expect(settled).toBe(false)
    admit(startedBox)
    await expect(response).resolves.toMatchObject({ box_id: 'box-1' })
  })

  it('aborts startup waiting and compensates when deferred quota rejects', async () => {
    const creatingBox = { ...startedBox, state: BoxState.CREATING, disk: 1 }
    const failure = new BoxCreationLimitExceededError(4, 3)
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn().mockRejectedValue(failure),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue(creatingBox)
    boxStateWaiter.waitForStarted.mockImplementation(async (_id, _org, _timeout, _onStarted, _snapshot, signal) => {
      await new Promise((_, reject) =>
        signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })), {
          once: true,
        }),
      )
    })

    await expect(
      controller.createBox(authContext as never, { image: 'boxlite/base' } as never, Context.user()),
    ).rejects.toBeInstanceOf(BoxCreationLimitExceededError)
    expect(speculativeAdmission.reject).toHaveBeenCalledWith(creatingBox, failure)
    // The speculative wait gets the same create snapshot as the plain path, so
    // the abort signal follows it instead of occupying its slot.
    const [, , , , snapshot, signal] = boxStateWaiter.waitForStarted.mock.calls[0]
    expect(snapshot).toEqual({ id: creatingBox.id, state: BoxState.CREATING, errorReason: undefined })
    expect(signal.aborted).toBe(true)
  })

  it('skips deferred admission for a warm-pool claim persisted as admitted', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.ADMITTED,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn(),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, creationAdmission: BoxCreationAdmission.ADMITTED })

    // The pool Box is already STARTED and was admitted at claim time; there
    // is no startup race left to overlap, so finalize must not run again.
    const response = await controller.createBox(
      authContext as never,
      { image: 'boxlite/base' } as never,
      Context.user(),
    )
    expect(response).toMatchObject({ box_id: 'box-1' })
    expect(speculativeAdmission.finalize).not.toHaveBeenCalled()
    expect(speculativeAdmission.reject).not.toHaveBeenCalled()
    expect(boxStateWaiter.waitForStarted).not.toHaveBeenCalled()
    expect(work.done).toHaveBeenCalledTimes(1)
  })

  it('lets deferred admission commit behind a startup wait timeout', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    let admissionSignal: AbortSignal | undefined
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn((_box, _work, _requested, signal) => {
        admissionSignal = signal
        return new Promise(() => undefined)
      }),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING, disk: 1 })
    boxStateWaiter.waitForStarted.mockRejectedValue(
      new RequestTimeoutException('Timed out waiting for box box-1 to reach STARTED'),
    )

    // The wait timing out is an observation failure, not a startup failure:
    // the box keeps starting, so the request fails but admission stays free
    // to commit (or expire) on its own.
    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toBeInstanceOf(
      RequestTimeoutException,
    )
    expect(admissionSignal?.aborted).toBe(false)
    expect(speculativeAdmission.reject).not.toHaveBeenCalled()
    // The token releases when the deferred admission settles, not when this
    // request returns; finalize is still in flight here.
    expect(work.done).not.toHaveBeenCalled()
  })

  it('aborts deferred admission and releases capacity when startup fails', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    let admissionSignal: AbortSignal | undefined
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn((_box, _work, _requested, signal) => {
        admissionSignal = signal
        return new Promise((_resolve, reject) =>
          signal?.addEventListener(
            'abort',
            () => reject(Object.assign(new Error('Box state wait aborted'), { name: 'AbortError' })),
            { once: true },
          ),
        )
      }),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING, disk: 1 })
    // The real waiter's settled startup failure is a BoxReadinessError; the
    // controller aborts finalize on exactly that class.
    boxStateWaiter.waitForStarted.mockRejectedValue(
      new BoxReadinessError({
        message: 'Box state transition failed',
        code: 'BOX_STATE_TRANSITION_FAILED',
        boxId: 'box-1',
      }),
    )

    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toBeInstanceOf(
      BoxReadinessError,
    )
    expect(admissionSignal?.aborted).toBe(true)
    // The token releases when the aborted finalize settles: the admission
    // chain's finally and the background reject cleanup each release it once,
    // and the release is idempotent.
    expect(work.done).toHaveBeenCalledTimes(2)
  })

  // A fast runner failure moves the box out of PENDING before the admitted
  // guard's UPDATE matches, so finalize rejects with the guard's 409 — the
  // admission race's own artifact of that same failure. The waiter's already
  // settled BoxReadinessError is the real cause and must win the report.
  it('does not let the admitted guard 409 mask the captured startup failure', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn(async () => {
        throw new BoxConflictError()
      }),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING, disk: 1 })
    boxStateWaiter.waitForStarted.mockRejectedValue(
      new BoxReadinessError({
        message: 'Box state transition failed',
        code: 'BOX_STATE_TRANSITION_FAILED',
        boxId: 'box-1',
      }),
    )

    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toBeInstanceOf(
      BoxReadinessError,
    )
    // The compensate path still records the admission-race artifact as the
    // persisted rejection reason; only the reported error changes.
    expect(speculativeAdmission.reject).toHaveBeenCalledWith(expect.anything(), expect.any(BoxConflictError))
  })

  // A commercial rejection (a real Commerce answer) is not an artifact: it
  // still wins the report over the readiness error it raced.
  it('keeps a commercial rejection winning the report over the captured startup failure', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const commercialRejection = new BoxCreationLimitExceededError(3, 3)
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn(async () => {
        throw commercialRejection
      }),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING, disk: 1 })
    boxStateWaiter.waitForStarted.mockRejectedValue(
      new BoxReadinessError({
        message: 'Box state transition failed',
        code: 'BOX_STATE_TRANSITION_FAILED',
        boxId: 'box-1',
      }),
    )

    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toBe(
      commercialRejection,
    )
  })

  // The reverse order of the guard-409 case above: admission settles first,
  // while the waiter is still pending. The 409 is the race's own artifact, and
  // the row already carries the runner's persisted verdict — so that verdict,
  // not the 409, is what the caller sees. One error-path read pays for it.
  it('reports the persisted ERROR reason when the admitted guard 409 wins the reverse race', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn(async () => {
        throw new BoxConflictError()
      }),
      reject: jest.fn().mockResolvedValue(undefined),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING, disk: 1 })
    // The waiter never settles: the admission failure wins the race outright.
    boxStateWaiter.waitForStarted.mockReturnValue(new Promise(() => undefined))
    boxService.findOneByIdOrName.mockResolvedValue({
      ...startedBox,
      state: BoxState.ERROR,
      errorReason: 'image pull failed',
    })

    const failure = await controller
      .createBox(authContext as never, {} as never, Context.user())
      .then(
        () => undefined,
        (error) => error,
      )
    expect(failure).toBeInstanceOf(BoxReadinessError)
    expect((failure as { getResponse(): Record<string, unknown> }).getResponse()).toMatchObject({
      code: 'BOX_STATE_TRANSITION_FAILED',
      message: expect.stringContaining('image pull failed'),
    })
    // Exactly the one error-path read, uncached, organization-scoped.
    expect(boxService.findOneByIdOrName).toHaveBeenCalledTimes(1)
    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('box-1', organization.id, undefined, undefined, false)
  })

  // The cleanup must not gate the answer: reject() runs in the background, so
  // the 429 returns while the reject compensation is still in flight. A
  // commercial rejection is not an admission-race artifact and is reported
  // untouched — no error-path read, no swallowing.
  it('answers the commercial 429 before the background reject cleanup settles', async () => {
    const work = {
      maxCreatedBoxes: Promise.resolve(3),
      resourceLimits: Promise.resolve({}),
      persistedAdmission: BoxCreationAdmission.PENDING,
      done: jest.fn().mockResolvedValue(undefined),
    }
    const commercialRejection = new BoxCreationLimitExceededError(4, 3)
    let releaseReject!: () => void
    const rejectGate = new Promise<void>((resolve) => {
      releaseReject = resolve
    })
    const speculativeAdmission = {
      isEnabled: jest.fn(() => true),
      start: jest.fn(() => work),
      finalize: jest.fn(async () => {
        throw commercialRejection
      }),
      reject: jest.fn(() => rejectGate),
    }
    const { controller, boxService, boxStateWaiter } = makeController(speculativeAdmission)
    boxService.create.mockResolvedValue({ ...startedBox, state: BoxState.CREATING, disk: 1 })
    boxStateWaiter.waitForStarted.mockReturnValue(new Promise(() => undefined))

    await expect(controller.createBox(authContext as never, {} as never, Context.user())).rejects.toBe(
      commercialRejection,
    )
    // The answer landed while the reject compensation is still in flight —
    // awaiting it here would have timed out on the gate above.
    expect(speculativeAdmission.reject).toHaveBeenCalledWith(expect.anything(), commercialRejection)
    expect(boxService.findOneByIdOrName).not.toHaveBeenCalled()
    releaseReject()
    await new Promise(setImmediate)
    expect(work.done).toHaveBeenCalled()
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
