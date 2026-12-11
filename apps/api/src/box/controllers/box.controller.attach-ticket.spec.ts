/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Reflector } from '@nestjs/core'
import { GUARDS_METADATA } from '@nestjs/common/constants'
import { ConflictException } from '@nestjs/common'
import { QueryFailedError } from 'typeorm'
import { AllExceptionsFilter } from '../../filters/all-exceptions.filter'
import { BoxController } from './box.controller'
import { BoxService } from '../services/box.service'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxAccessGuard } from '../guards/box-access.guard'
import { AttachTicketService } from '../services/attach-ticket.service'
import { billingAdmission } from '../services/billing-admission'
import { RequiredOrganizationResourcePermissions } from '../../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { AUDIT_TARGET_ID } from '../../audit/decorators/audit.decorator'

/** The two Redis calls `AttachTicketService` makes, over a map. */
function fakeRedis() {
  const store = new Map<string, string>()
  return {
    store,
    set: async (key: string, value: string) => (store.set(key, value), 'OK'),
    getdel: async (key: string) => {
      const value = store.get(key) ?? null
      store.delete(key)
      return value
    },
  }
}

function makeController() {
  // The real admission guard, so issuance exercises the controller↔service
  // contract the attach upgrade then relies on.
  const boxService = {
    findOneByIdOrName: jest
      .fn()
      .mockResolvedValue({ id: 'box-uuid', organizationId: 'org-1', creationAdmission: BoxCreationAdmission.ADMITTED }),
    assertCommerciallyAdmitted: BoxService.prototype.assertCommerciallyAdmitted,
  }
  // The constructor subscribes to box events on a duplicate connection.
  const redis = fakeRedis()
  const attachTickets = new AttachTicketService(redis as never)
  const controller = new BoxController(
    {} as never,
    boxService as never,
    { duplicate: () => ({ subscribe: jest.fn(), on: jest.fn() }) } as never,
    attachTickets,
  )
  return { controller, boxService, attachTickets, store: redis.store }
}

async function readHttpFailure(attempt: Promise<unknown>, path: string) {
  const error = await attempt.then(
    () => {
      throw new Error('Expected the request to fail')
    },
    (failure: unknown) => failure,
  )
  const json = jest.fn()
  const status = jest.fn().mockReturnValue({ json })
  const setHeader = jest.fn()
  const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn() } as never)
  await filter.catch(error, {
    switchToHttp: () => ({
      getResponse: () => ({ status, setHeader }),
      getRequest: () => ({ path, url: path }),
    }),
  } as never)
  return { status: status.mock.calls[0][0], code: json.mock.calls[0][0].code, headers: setHeader.mock.calls }
}

function unavailablePostgres() {
  return new QueryFailedError('SELECT box', [], Object.assign(new Error('Postgres unavailable'), { code: '08006' }))
}

function authorizeBoxLookup(handler: (...args: never[]) => unknown, lookupError: Error) {
  const guard = new BoxAccessGuard({ getOrganizationId: jest.fn().mockRejectedValue(lookupError) } as never)
  return guard.canActivate({
    getHandler: () => handler,
    switchToHttp: () => ({
      getRequest: () => ({ params: { boxIdOrName: 'my-box' }, user: { organizationId: 'org-1', role: 'user' } }),
    }),
  } as never)
}

describe('BoxController.createAttachTicket', () => {
  // A ticket unlocks an interactive shell, so it takes what exec takes.
  it('requires write:boxes on a box the caller can reach', () => {
    const handler = BoxController.prototype.createAttachTicket
    expect(new Reflector().get(RequiredOrganizationResourcePermissions, handler)).toEqual([
      OrganizationResourcePermission.WRITE_BOXES,
    ])
    expect(Reflect.getMetadata(GUARDS_METADATA, handler)).toContain(BoxAccessGuard)
  })

  it.each([
    ['a Postgres outage', unavailablePostgres, 503, 'database_error', [['Retry-After', '5']]],
    ['a program error', () => new TypeError('bad lookup'), 500, 'internal', []],
  ] as const)(
    '[R093] reports %s during the ticket authorization lookup',
    async (_name, makeError, status, code, headers) => {
      const attempt = authorizeBoxLookup(BoxController.prototype.createAttachTicket, makeError())
      await expect(readHttpFailure(attempt, '/api/box/my-box/attach-tickets')).resolves.toEqual({
        status,
        code,
        headers,
      })
    },
  )

  it('[R093] reports a database outage during the handler’s Box lookup', async () => {
    const { controller, boxService } = makeController()
    boxService.findOneByIdOrName.mockRejectedValue(unavailablePostgres())
    const caller = { userId: 'user-1', organizationId: 'org-1' } as never
    const attempt = controller.createAttachTicket(caller, 'my-box', { executionId: 'exec-1' })

    await expect(readHttpFailure(attempt, '/api/box/my-box/attach-tickets')).resolves.toEqual({
      status: 503,
      code: 'database_error',
      headers: [['Retry-After', '5']],
    })
  })

  it('[R176] reports a generic Box authorization lookup outage as a database error', async () => {
    const attempt = authorizeBoxLookup(BoxController.prototype.getBox, unavailablePostgres())

    await expect(readHttpFailure(attempt, '/api/box/my-box')).resolves.toEqual({
      status: 503,
      code: 'database_error',
      headers: [['Retry-After', '5']],
    })
  })

  // The attach upgrade compares the ticket's box with the box it resolves,
  // so the ticket names the box by id whatever the caller called it.
  it('issues a ticket bound to the caller, the box id and the execution', async () => {
    const { controller, boxService, attachTickets } = makeController()
    const authContext = { userId: 'user-1', organizationId: 'org-1' } as never

    const issued = await controller.createAttachTicket(authContext, 'my-box', { executionId: 'exec-1' })

    expect(boxService.findOneByIdOrName).toHaveBeenCalledWith('my-box', 'org-1')
    expect(issued.expiresIn).toBe(30)
    expect(issued).not.toHaveProperty('attachError')
    await expect(attachTickets.consume(issued.ticket)).resolves.toEqual({
      userId: 'user-1',
      organizationId: 'org-1',
      boxId: 'box-uuid',
      execId: 'exec-1',
    })
  })

  it('returns a usable ticket with the current billing reason when attach is blocked', async () => {
    const { controller, attachTickets } = makeController()
    const caller = { userId: 'user-1', organizationId: 'org-1' } as never
    billingAdmission.replace(['org-1'])
    try {
      const issued = await controller.createAttachTicket(caller, 'my-box', { executionId: 'exec-1' })
      expect(issued.attachError).toEqual({
        code: 'insufficient_balance',
        message: 'Insufficient balance. Top up your organization to continue.',
      })
      await expect(attachTickets.consume(issued.ticket)).resolves.toMatchObject({ boxId: 'box-uuid', execId: 'exec-1' })
    } finally {
      billingAdmission.replace([])
    }
  })

  // So the attach is judged by the key's permissions, and refused once the
  // key is revoked or expires, rather than by the user's interactive role.
  it('records the API key that bought the ticket', async () => {
    const { controller, attachTickets } = makeController()
    const authContext = { userId: 'user-1', organizationId: 'org-1', apiKey: { keyHash: 'key-hash-1' } } as never

    const issued = await controller.createAttachTicket(authContext, 'my-box', { executionId: 'exec-1' })

    await expect(attachTickets.consume(issued.ticket)).resolves.toMatchObject({ apiKeyHash: 'key-hash-1' })
  })

  // The attach upgrade refuses unadmitted Boxes, so issuing must refuse them
  // first: no ticket is ever minted for pending or rejected rows — not even a
  // billing-blocked one carrying an attachError, because the admission refusal
  // precedes the billing gate.
  it.each([BoxCreationAdmission.PENDING, BoxCreationAdmission.REJECTED])(
    'refuses a ticket for a %s box with 409 and persists nothing',
    async (creationAdmission) => {
      const { controller, boxService, store } = makeController()
      boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-uuid', creationAdmission })
      const authContext = { userId: 'user-1', organizationId: 'org-1' } as never
      billingAdmission.replace(['org-1'])
      try {
        const attempt = controller.createAttachTicket(authContext, 'my-box', { executionId: 'exec-1' })

        await expect(attempt).rejects.toBeInstanceOf(ConflictException)
        await expect(attempt).rejects.toMatchObject({ status: 409 })
        expect(store.size).toBe(0)
      } finally {
        billingAdmission.replace([])
      }
    },
  )

  // The audit error handler keeps whatever target the route resolved, so a
  // refusal asked for by friendly name must be audited against the Box ID.
  it('records the resolved Box ID before refusing an unadmitted box', async () => {
    const { controller, boxService } = makeController()
    boxService.findOneByIdOrName.mockResolvedValue({ id: 'box-uuid', creationAdmission: BoxCreationAdmission.PENDING })
    const request = {} as never
    const authContext = { userId: 'user-1', organizationId: 'org-1' } as never

    await expect(
      controller.createAttachTicket(authContext, 'my-box', { executionId: 'exec-1' }, request),
    ).rejects.toMatchObject({ status: 409 })
    expect(request[AUDIT_TARGET_ID]).toBe('box-uuid')
  })
})
