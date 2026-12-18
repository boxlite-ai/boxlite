/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { type ExecutionContext, type INestApplication, NotFoundException } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxService } from '../box/services/box.service'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { SystemRole } from '../user/enums/system-role.enum'
import { BoxliteBoxController } from './boxlite-box.controller'

jest.mock('uuid', () => ({ v4: jest.fn(() => 'mock-uuid'), validate: jest.fn(() => true) }))

describe('Box existence over HTTP', () => {
  let app: INestApplication
  let url: string
  const box = { id: 'aB3cD4eF5gH6', name: 'my-box', state: BoxState.STARTED }
  const findOneByIdOrName = jest.fn()
  const toBoxDtoWithExitCode = jest.fn()

  beforeAll(async () => {
    const moduleRef = await Test.createTestingModule({
      controllers: [BoxliteBoxController],
      providers: [{ provide: BoxService, useValue: { findOneByIdOrName, toBoxDtoWithExitCode } }],
    })
      .useMocker(() => ({}))
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          context.switchToHttp().getRequest().user = {
            userId: 'user-1',
            role: SystemRole.USER,
            organizationId: 'org-1',
            organization: { id: 'org-1' },
          }
          return true
        },
      })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = moduleRef.createNestApplication({ logger: false })
    await app.listen(0, '127.0.0.1')
    url = await app.getUrl()
  })

  beforeEach(() => {
    findOneByIdOrName.mockReset().mockResolvedValue(box)
    toBoxDtoWithExitCode.mockReset().mockResolvedValue(box)
  })

  afterAll(async () => {
    await app?.close()
  })

  it.each([
    ['/v1/boxes', box.id],
    ['/v1/acme/boxes', box.name],
  ])('HEAD %s/%s checks existence without loading details', async (path, key) => {
    const response = await fetch(`${url}${path}/${key}`, { method: 'HEAD' })
    expect(response.status).toBe(204)
    expect(await response.text()).toBe('')
    expect(findOneByIdOrName).toHaveBeenCalledWith(key, 'org-1')
    expect(toBoxDtoWithExitCode).not.toHaveBeenCalled()
  })

  it.each([
    [new NotFoundException(), 404],
    [new Error('lookup failed'), 500],
  ] as const)('HEAD propagates %p as %i', async (error, status) => {
    findOneByIdOrName.mockRejectedValueOnce(error)
    const response = await fetch(`${url}/v1/boxes/${box.id}`, { method: 'HEAD' })
    expect(response.status).toBe(status)
  })

  it('GET still returns the box details', async () => {
    const response = await fetch(`${url}/v1/boxes/${box.id}`)
    expect(response.status).toBe(200)
    expect(await response.json()).toMatchObject({ box_id: box.id })
  })
})
