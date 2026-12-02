// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import React, { act } from 'react'
import { createRoot } from 'react-dom/client'
import { expect, it, vi } from 'vitest'
import { useAppMutation, useAppSql, useEndUserAction } from './useAppMutations'

const post = vi.hoisted(() => vi.fn())
vi.mock('@/lib/apps/client', () => ({
  useAppsScope: () => ({ client: { post }, organizationId: 'org', canWrite: true }),
}))
vi.mock('../queries/useAppsQuery', () => ({ useAppEnv: () => 'review' }))

it('uses canonical App routes for environment branching, SQL results and end-user sessions', async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const client = new QueryClient()
  const root = createRoot(document.createElement('div'))
  let hooks!: {
    app: ReturnType<typeof useAppMutation>
    sql: ReturnType<typeof useAppSql>
    users: ReturnType<typeof useEndUserAction>
  }
  function Probe() {
    hooks = { app: useAppMutation(), sql: useAppSql(), users: useEndUserAction() }
    return null
  }
  act(() =>
    root.render(
      <QueryClientProvider client={client}>
        <Probe />
      </QueryClientProvider>,
    ),
  )
  try {
    await act(async () => {
      await hooks.app.mutateAsync({
        kind: 'createEnvironment',
        appId: 'demo',
        name: 'review',
        from: 'main',
        withData: true,
      })
      expect(post).toHaveBeenLastCalledWith('/apps/demo/envs', { name: 'review', from: 'main', with_data: true })
      post.mockResolvedValueOnce({
        data: {
          columns: ['payload', 'enabled'],
          rows: [
            [{ k: 'v' }, true],
            [null, false],
          ],
        },
      })
      const page = await hooks.sql.mutateAsync({ appId: 'demo', query: 'select payload, enabled from items' })
      expect(post).toHaveBeenLastCalledWith('/apps/demo/envs/review/db/sql', {
        query: 'select payload, enabled from items',
        write: undefined,
        explain: undefined,
      })
      expect(page.rows).toEqual([
        ['{"k":"v"}', true],
        [null, false],
      ])
      await hooks.users.mutateAsync({ appId: 'demo', userId: 'uid/1', op: 'signout' })
      expect(post).toHaveBeenLastCalledWith('/apps/demo/envs/review/auth/users/uid%2F1/signout')
    })
  } finally {
    act(() => root.unmount())
    client.clear()
  }
})
