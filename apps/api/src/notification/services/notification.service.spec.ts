import { NotificationService } from './notification.service'
import { BoxCreationAdmission } from '../../box/enums/box-creation-admission.enum'

describe('NotificationService commercial admission', () => {
  function makeService() {
    const boxService = { toBoxDto: jest.fn().mockResolvedValue({ id: 'box-1' }) }
    const emitter = { emitBoxCreated: jest.fn() }
    const service = new NotificationService(emitter as never, {} as never, boxService as never, {} as never)
    return { service, boxService, emitter }
  }

  it('withholds a pending create notification', async () => {
    const { service, boxService, emitter } = makeService()

    await service.handleBoxCreated({ box: { creationAdmission: BoxCreationAdmission.PENDING } } as never)

    expect(boxService.toBoxDto).not.toHaveBeenCalled()
    expect(emitter.emitBoxCreated).not.toHaveBeenCalled()
  })

  it('publishes the create notification after admission', async () => {
    const { service, emitter } = makeService()

    await service.handleBoxAdmitted({ box: { creationAdmission: BoxCreationAdmission.ADMITTED } } as never)

    expect(emitter.emitBoxCreated).toHaveBeenCalledWith({ id: 'box-1' })
  })
})
