/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ManagedDomainController } from './managed-domain.controller'

describe('Managed domain deletion permissions', () => {
  it.each([
    ['read:apps', false, false],
    ['write:apps', true, false],
    ['write:boxes', false, true],
  ])('checks %s against the locked binding', async (permission, app, box) => {
    const deleteManaged = jest.fn()
    const controller = new ManagedDomainController({ deleteManaged } as never)
    await controller.delete(
      {
        role: 'user',
        organizationId: 'org',
        organization: { appHostingPermissions: ['write:apps', 'read:apps'] },
        organizationUser: { role: 'member', assignedRoles: [{ permissions: [permission] }] },
      } as never,
      'owned.example',
    )
    expect(deleteManaged).toHaveBeenCalledWith('org', 'owned.example', { app, box })
  })
})
