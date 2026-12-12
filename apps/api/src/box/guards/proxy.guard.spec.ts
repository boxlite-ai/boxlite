/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ProxyGuard } from './proxy.guard'

it('[R160] denies an authenticated caller without the proxy role', async () => {
  const context = {
    switchToHttp: () => ({ getRequest: () => ({ user: { role: 'user', userId: 'user-1' } }) }),
  } as never

  await expect(new ProxyGuard().canActivate(context)).rejects.toMatchObject({
    status: 403,
    response: { code: 'permission_denied' },
  })
})
