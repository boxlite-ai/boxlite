import { WebhookEventHandlerService } from './webhook-event-handler.service'
import { BoxCreationAdmission } from '../../box/enums/box-creation-admission.enum'
import { WebhookEvent } from '../constants/webhook-events.constants'

describe('WebhookEventHandlerService commercial admission', () => {
  function makeService() {
    const webhooks = {
      isEnabled: jest.fn().mockReturnValue(true),
      sendWebhook: jest.fn().mockResolvedValue(undefined),
    }
    return { service: new WebhookEventHandlerService(webhooks as never), webhooks }
  }

  it('withholds a pending create webhook', async () => {
    const { service, webhooks } = makeService()

    await service.handleBoxCreated({ box: { creationAdmission: BoxCreationAdmission.PENDING } } as never)

    expect(webhooks.sendWebhook).not.toHaveBeenCalled()
  })

  it('sends the create webhook after admission', async () => {
    const { service, webhooks } = makeService()
    const event = {
      box: {
        id: 'box-1',
        organizationId: 'org-1',
        creationAdmission: BoxCreationAdmission.ADMITTED,
        state: 'started',
        createdAt: new Date('2026-12-05T00:00:00Z'),
      },
    }

    await service.handleBoxAdmitted(event as never)

    expect(webhooks.sendWebhook).toHaveBeenCalledWith('org-1', WebhookEvent.BOX_CREATED, expect.anything())
  })
})
