// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { renderToStaticMarkup } from 'react-dom/server'
import { useSvix } from 'svix-react'
import { expect, it, vi } from 'vitest'
import { BannerProvider } from '@/components/Banner'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { useWebhookAppPortalAccessQuery } from '@/hooks/queries/useWebhookAppPortalAccessQuery'
import { SvixProvider } from './SvixProvider'

vi.mock('@/hooks/useApi', () => ({ useApi: () => ({ axiosInstance: { post: () => new Promise(() => {}) } }) }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org-1' } }),
}))

function ActiveApplication() {
  return <span>{useSvix().appId}</span>
}

it('uses the selected organization UID with just the portal credential', () => {
  const client = new QueryClient()
  client.setQueryData(queryKeys.webhooks.appPortalAccess('org-1'), { token: 'portal-token' })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <BannerProvider>
        <SvixProvider>
          <ActiveApplication />
        </SvixProvider>
      </BannerProvider>
    </QueryClientProvider>,
  )
  expect(html).toContain('<span>org-1</span>')
  expect(client.getQueryCache().getAll()).toHaveLength(1)
  client.clear()
})

it('withholds the previous portal credential while switching organizations', async () => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  const client = new QueryClient({ defaultOptions: { queries: { placeholderData: keepPreviousData } } })
  client.setQueryData(queryKeys.webhooks.appPortalAccess('org-1'), { token: 'first' })
  const host = document.createElement('div')
  const root = createRoot(host)
  function Credential({ id }: { id: string }) {
    const { data } = useWebhookAppPortalAccessQuery(id)
    return <span>{data?.token ?? 'loading'}</span>
  }
  const select = (id: string) =>
    act(async () => {
      root.render(
        <QueryClientProvider client={client}>
          <Credential id={id} />
        </QueryClientProvider>,
      )
    })
  try {
    await select('org-1')
    expect(host.textContent).toBe('first')
    await select('org-2')
    expect(host.textContent).toBe('loading')
  } finally {
    act(() => root.unmount())
    client.clear()
  }
})
