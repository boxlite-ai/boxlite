import { EventEmitter2 } from '@nestjs/event-emitter'
import { BoxCreationCompensationService } from './box-creation-compensation.service'
import { Box } from '../entities/box.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxConflictError } from '../errors/box-conflict.error'

function box(state: BoxState, pending: boolean) {
  return {
    id: 'box-1',
    organizationId: 'org-1',
    name: 'box-1',
    state,
    pending,
    desiredState: BoxDesiredState.STARTED,
    creationAdmission: BoxCreationAdmission.REJECTED,
  } as any
}

function makeService(initial = box(BoxState.STARTED, false)) {
  const boxRepository = {
    findOne: jest.fn().mockResolvedValue(initial),
    updateWhere: jest.fn().mockImplementation(async (_id, { updateData }) => ({ ...initial, ...updateData })),
    findExpiredPendingAdmission: jest.fn().mockResolvedValue([]),
    findRejectedForCompensation: jest.fn().mockResolvedValue({ boxes: [], cursor: undefined }),
    countRejectedForCompensation: jest.fn().mockResolvedValue(0),
    transitionCreationAdmission: jest.fn(),
  }
  const jobs = { exists: jest.fn().mockResolvedValue(false) }
  Object.assign(boxRepository, { manager: { getRepository: () => jobs } })
  const eventEmitter = { emit: jest.fn() }
  const lease = { signal: new AbortController().signal, release: jest.fn().mockResolvedValue(undefined) }
  const lock = {
    acquireLease: jest.fn(async () => ({
      signal: new AbortController().signal,
      release: jest.fn().mockResolvedValue(undefined),
    })),
  }
  const quota = { releaseExisting: jest.fn().mockResolvedValue(undefined), enabled: true }
  const service = new BoxCreationCompensationService(
    boxRepository as any,
    eventEmitter as unknown as EventEmitter2,
    lock as any,
    quota as any,
  )
  return { service, boxRepository, eventEmitter, lock, quota, jobs, lease }
}

describe('BoxCreationCompensationService', () => {
  it.each(['admitted', 'reserved', 'retired'])(
    'checks the locked cleanup owner after a stale scan (%s)',
    async (state) => {
      const scanned = box(BoxState.CREATING, true)
      const { service, boxRepository, eventEmitter } = makeService(scanned)
      const current = { ...scanned }
      if (state === 'admitted') current.creationAdmission = BoxCreationAdmission.ADMITTED
      const manager = { query: jest.fn().mockResolvedValue(state === 'reserved' ? [{ pending: true }] : []) }
      const destroy = jest.fn()
      boxRepository.updateWhere.mockImplementation(async (_id, { onLocked, updateData }) => {
        await onLocked?.(manager, current)
        destroy()
        return { ...current, ...updateData }
      })
      await service.request(scanned.id)
      expect(destroy).toHaveBeenCalledTimes(state === 'retired' ? 1 : 0)
      expect(eventEmitter.emit).toHaveBeenCalledTimes(state === 'retired' ? 1 : 0)
    },
  )

  it('waits for CREATE to settle before destroying a rejected Box', async () => {
    const { service, boxRepository, eventEmitter, jobs } = makeService(box(BoxState.CREATING, true))
    jobs.exists.mockResolvedValue(true)

    await service.request('box-1')

    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('does not strand a rejected ERROR Box after its lifecycle job settles', async () => {
    const { service, boxRepository, eventEmitter, jobs } = makeService(box(BoxState.ERROR, true))
    jobs.exists.mockResolvedValue(false)

    await service.request('box-1')

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        whereCondition: { pending: true, state: BoxState.ERROR, desiredState: BoxDesiredState.STARTED },
      }),
    )
    expect(eventEmitter.emit).toHaveBeenCalledWith(BoxEvents.DESTROYED, expect.anything())
  })

  it('pins the entity contract the ERROR mapping relies on', () => {
    // validateDesiredStateTransition refuses DESTROYED from UNKNOWN, so the
    // plain soft delete fails assertValid before any update runs; recording
    // the error first is what makes the teardown land.
    const stuck = { ...box(BoxState.UNKNOWN, true), id: 'abcd1234efgh' } as any
    const softDelete = Box.getSoftDeleteUpdate(stuck)
    expect(() => Object.assign(Object.create(Box.prototype), stuck, softDelete).assertValid()).toThrow(
      'not in a valid state to be destroyed',
    )
    const errored = Object.assign(Object.create(Box.prototype), stuck, softDelete, {
      state: BoxState.ERROR,
      recoverable: false,
    })
    expect(() => errored.assertValid()).not.toThrow()
  })

  it('rotates the rejected scan cursor across pages', async () => {
    const page = (suffix: string, updatedAtMicros: string) => ({
      boxes: Array.from({ length: 100 }, (_, index) => ({
        ...box(BoxState.ERROR, false),
        id: `box-${suffix}-${index}`,
        creationAdmissionUpdatedAt: new Date(updatedAtMicros),
      })),
      cursor: { updatedAtMicros, id: `box-${suffix}-99` },
    })
    const { service, boxRepository } = makeService(box(BoxState.ERROR, false))
    boxRepository.findRejectedForCompensation
      .mockResolvedValueOnce(page('a', '2026-01-01T00:00:00.000123Z'))
      .mockResolvedValueOnce(page('b', '2026-01-02T00:00:00.000123Z'))
      // The repository returns a cursor for every non-empty page, so the short
      // page carries one too: the wrap below is decided by the page length.
      .mockResolvedValueOnce({
        boxes: page('c', '2026-01-03T00:00:00.000123Z').boxes.slice(0, 5),
        cursor: { updatedAtMicros: '2026-01-03T00:00:00.000123Z', id: 'box-c-4' },
      })

    await service.reconcile()
    await service.reconcile()
    const [, secondCursor] = boxRepository.findRejectedForCompensation.mock.calls[1] as [
      number,
      { updatedAtMicros: string; id: string },
    ]
    // The cursor is the raw microsecond timestamp the repository returned, not
    // a hydrated Date — binding a truncated value back replays the page.
    expect(secondCursor).toEqual({ updatedAtMicros: '2026-01-01T00:00:00.000123Z', id: 'box-a-99' })

    await service.reconcile()
    const [, thirdCursor] = boxRepository.findRejectedForCompensation.mock.calls[2] as [
      number,
      { updatedAtMicros: string; id: string },
    ]
    expect(thirdCursor).toEqual({ updatedAtMicros: '2026-01-02T00:00:00.000123Z', id: 'box-b-99' })

    // A short page wraps the cursor back to the scan head.
    await service.reconcile()
    const [, fourthCursor] = boxRepository.findRejectedForCompensation.mock.calls[3] as [
      number,
      { updatedAtMicros: string; id: string } | undefined,
    ]
    expect(fourthCursor).toBeUndefined()
  })

  it('destroys a rejected Box stranded in an intermediate state with no lifecycle job', async () => {
    // The dispatch never landed (process exit between persist and dispatch):
    // no job will ever settle, so waiting on the state would strand the row.
    // validateDesiredStateTransition refuses DESTROYED from UNKNOWN, so the
    // destroy records the failure on the row first.
    const { service, boxRepository, eventEmitter, jobs } = makeService(box(BoxState.UNKNOWN, true))
    jobs.exists.mockResolvedValue(false)

    await service.request('box-1')

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        updateData: expect.objectContaining({ state: BoxState.ERROR, recoverable: false }),
        lockTimeoutMs: expect.any(Number),
      }),
    )
    expect(eventEmitter.emit).toHaveBeenCalledWith(BoxEvents.DESTROYED, expect.anything())
  })

  it('never re-runs the soft delete for an already-destroyed rejected Box', async () => {
    // getSoftDeleteUpdate mints a fresh name each pass; repeating it would
    // grow the unique (organizationId, name) index until PostgreSQL refuses.
    // The destroy pipeline already fired its event, so nothing re-emits.
    const { service, boxRepository, eventEmitter, jobs } = makeService(box(BoxState.DESTROYED, true))
    jobs.exists.mockResolvedValue(false)

    await service.request('box-1')

    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('re-emits only the destroy event when the soft delete already committed', async () => {
    const { service, boxRepository, eventEmitter, jobs } = makeService({
      ...box(BoxState.CREATING, true),
      desiredState: BoxDesiredState.DESTROYED,
    })
    jobs.exists.mockResolvedValue(false)

    await service.request('box-1')

    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(eventEmitter.emit).toHaveBeenCalledWith(BoxEvents.DESTROYED, expect.anything())
  })

  it('does not destroy a rejected Box whose checkpoint restore job is still in flight', async () => {
    // Any in-flight lifecycle job owns the transition — including the
    // IMPORT_CHECKPOINT job a checkpoint restore runs under.
    const { service, boxRepository, eventEmitter, jobs } = makeService(box(BoxState.RESTORING, true))
    jobs.exists.mockResolvedValue(true)

    await service.request('box-1')

    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('keeps scanning with the switches off but leaves the quota alone', async () => {
    // An emergency rollback must not strand in-flight pending/rejected rows;
    // the quota release, however, only applies while the quota switch is on.
    const pending = { ...box(BoxState.CREATING, true), creationAdmission: BoxCreationAdmission.PENDING }
    const { service, boxRepository, quota } = makeService(pending)
    ;(quota as any).enabled = false
    boxRepository.findExpiredPendingAdmission.mockResolvedValue([pending])

    await service.reconcile()

    expect(boxRepository.transitionCreationAdmission).toHaveBeenCalled()
    expect(quota.releaseExisting).not.toHaveBeenCalled()
  })

  it('reuses the existing destroy lifecycle after CREATE settles', async () => {
    const { service, boxRepository, eventEmitter } = makeService()

    await service.request('box-1')

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        whereCondition: { pending: false, state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED },
      }),
    )
    expect(eventEmitter.emit).toHaveBeenCalledWith(
      BoxEvents.DESTROYED,
      expect.objectContaining({ box: expect.anything() }),
    )
  })

  it('surfaces a concurrent second pass as a logged conflict instead of a failed task', async () => {
    // The soft delete flips desiredState to DESTROYED, so a second pass that
    // read the row before the first commit matches nothing on the pinned
    // whereCondition and updateWhere answers BoxConflictError. The drain logs
    // it and the task still resolves, so the queue never poisons.
    const { service, boxRepository, eventEmitter } = makeService()
    boxRepository.updateWhere.mockRejectedValue(new BoxConflictError())
    const error = jest.spyOn((service as any).logger, 'error').mockImplementation(() => undefined)

    await expect(service.request('box-1')).resolves.toBeUndefined()

    expect(error).toHaveBeenCalledWith(expect.stringContaining('Failed to compensate rejected Box'))
    expect(eventEmitter.emit).not.toHaveBeenCalled()
  })

  it('rejects expired pending admissions and releases their reservations', async () => {
    const pending = { ...box(BoxState.CREATING, true), creationAdmission: BoxCreationAdmission.PENDING }
    const { service, boxRepository, quota, lock } = makeService(pending)
    boxRepository.findExpiredPendingAdmission.mockResolvedValue([pending])

    await service.reconcile()

    expect(boxRepository.transitionCreationAdmission).toHaveBeenCalledWith(
      'box-1',
      BoxCreationAdmission.PENDING,
      BoxCreationAdmission.REJECTED,
      'Commercial admission did not complete',
    )
    expect(quota.releaseExisting).toHaveBeenCalledWith('org-1', 'box-1')
    const issuedLease = (await lock.acquireLease.mock.results[0].value) as { release: jest.Mock }
    expect(issuedLease.release).toHaveBeenCalled()
  })

  it('bounds queued compensation while retaining PostgreSQL as the retry source', async () => {
    const { service } = makeService()
    ;(service as any).compensate = jest.fn().mockReturnValue(new Promise<void>(() => undefined))

    for (let index = 0; index < 145; index++) service.request(`box-${index}`)

    expect((service as any).queue).toHaveLength(128)
    expect((service as any).tasks.size).toBe(144)
  })

  it('coalesces duplicate compensation for the same Box', async () => {
    const { service, boxRepository } = makeService()
    let release!: (value: unknown) => void
    boxRepository.updateWhere.mockReturnValue(new Promise((resolve) => (release = resolve)))

    const first = service.request('box-1')
    const second = service.request('box-1')

    expect(second).toBe(first)
    expect(boxRepository.findOne).toHaveBeenCalledTimes(1)
    release({ ...box(BoxState.STARTED, false), pending: true })
    await first
  })
})
