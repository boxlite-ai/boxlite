import { SpeculativeCreateAdmissionService } from './speculative-create-admission.service'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { BoxState } from '../box/enums/box-state.enum'

function makeService() {
  const commerce = { resolveMaxCreatedBoxes: jest.fn().mockResolvedValue(3) }
  const limits = {
    resolve: jest.fn().mockResolvedValue({ maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }),
  }
  const quota = {
    enabled: true,
    reserveExisting: jest.fn().mockResolvedValue(undefined),
    releaseExisting: jest.fn().mockResolvedValue(undefined),
    trackCommitted: jest.fn().mockResolvedValue(undefined),
  }
  const admitted = { id: 'box-1', organizationId: 'org-1', state: BoxState.STARTED }
  const repository = {
    transitionCreationAdmission: jest.fn().mockResolvedValue(admitted),
    findOne: jest.fn().mockResolvedValue(admitted),
  }
  const compensation = { request: jest.fn().mockResolvedValue(undefined) }
  const service = new SpeculativeCreateAdmissionService(
    commerce as any,
    limits as any,
    quota as any,
    repository as any,
    compensation as any,
    { get: () => true } as any,
  )
  const work = { maxCreatedBoxes: Promise.resolve(3), resourceLimits: Promise.resolve(limits.resolve()) }
  return { service, commerce, limits, quota, repository, compensation, work }
}

describe('SpeculativeCreateAdmissionService', () => {
  it('reserves quota after Runner dispatch and then marks the Box admitted', async () => {
    const { service, quota, repository, work } = makeService()
    const order: string[] = []
    quota.reserveExisting.mockImplementation(async () => void order.push('reserve'))
    repository.transitionCreationAdmission.mockImplementation(async () => {
      order.push('admit')
      return { id: 'box-1', organizationId: 'org-1', state: BoxState.STARTED }
    })

    await service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 })

    expect(order).toEqual(['reserve', 'admit'])
    expect(quota.reserveExisting).toHaveBeenCalledWith('org-1', 'box-1', 3)
    expect(quota.trackCommitted).toHaveBeenCalledWith('org-1', 'box-1')
  })

  it('releases the reservation when CREATE already reached an excluded state', async () => {
    const { service, quota, repository, work } = makeService()
    repository.findOne.mockResolvedValue({ id: 'box-1', state: BoxState.ERROR })

    await service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 1, mem: 1, disk: 1 })

    expect(quota.releaseExisting).toHaveBeenCalledWith('org-1', 'box-1')
  })

  it('rejects commercial per-box limits before reserving quota', async () => {
    const { service, quota, work } = makeService()

    await expect(
      service.finalize({ id: 'box-1', organizationId: 'org-1' }, work, { cpu: 8, mem: 1, disk: 1 }),
    ).rejects.toThrow()

    expect(quota.reserveExisting).not.toHaveBeenCalled()
  })

  it('persists rejection and schedules compensation', async () => {
    const { service, quota, repository, compensation } = makeService()

    await service.reject({ id: 'box-1', organizationId: 'org-1' }, new Error('quota'))

    expect(repository.transitionCreationAdmission).toHaveBeenCalledWith(
      'box-1',
      BoxCreationAdmission.PENDING,
      BoxCreationAdmission.REJECTED,
      'Error: quota',
    )
    expect(quota.releaseExisting).toHaveBeenCalledWith('org-1', 'box-1')
    expect(compensation.request).toHaveBeenCalledWith('box-1')
  })
})
