// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { fireEvent, within, screen } from '@testing-library/dom'
import { AgentHandoffPanel } from '@/components/apps/AgentHandoffPanel'
import { OrganizationScope } from '@/components/apps/OrganizationScope'
import { VolumeFilesSheet } from '@/components/apps/VolumeFiles'
import { DatabaseTab } from '@/components/apps/tabs/DatabaseTab'
import { DomainsTab } from '@/components/apps/tabs/DomainsTab'
import type { AppDetail } from './types'
import { ApiClient } from '@/api/apiClient'
import { useCreateApp } from '@/hooks/mutations/useAppMutations'
import { useAppQuery, useAppsQuery } from '@/hooks/queries/useAppsQuery'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { keepPreviousData, QueryClient, QueryClientProvider } from '@tanstack/react-query'
import axios, { AxiosError, type AxiosResponse, type InternalAxiosRequestConfig } from 'axios'
import { act, useState, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter, useLocation, useSearchParams } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const state = vi.hoisted(() => ({
  organization: { id: 'org-a' } as { id: string } | null,
  organizationAppPermissions: ['read:apps'],
  organizationMembersStatus: 'ready',
  permitted: true,
  refreshPermissions: vi.fn(async () => undefined),
  api: null as ApiClient | null,
}))
vi.mock('@/hooks/useApi', () => ({ useApi: () => state.api }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: state.organization && {
      ...state.organization,
      appHostingPermissions: state.organizationAppPermissions,
    },
    authenticatedUserHasPermission: () => state.permitted,
    organizationMembersStatus: state.organizationMembersStatus,
    refreshOrganizationPermissions: state.refreshPermissions,
  }),
}))

describe('cloud App organization isolation', () => {
  let root: Root
  let host: HTMLDivElement
  let cache: QueryClient
  let requests: InternalAxiosRequestConfig[]
  let respond: (request: InternalAxiosRequestConfig) => Promise<AxiosResponse>
  const adapter = axios.defaults.adapter
  const clipboard = Object.getOwnPropertyDescriptor(navigator, 'clipboard')
  const response = (request: InternalAxiosRequestConfig, data: unknown): AxiosResponse => ({
    config: request,
    data,
    status: 200,
    statusText: 'OK',
    headers: {},
  })

  function render(children: ReactNode, path = '/dashboard/apps') {
    act(() =>
      root.render(
        <QueryClientProvider client={cache}>
          <MemoryRouter initialEntries={[path]}>{children}</MemoryRouter>
        </QueryClientProvider>,
      ),
    )
  }

  async function settled() {
    await act(async () => {
      await vi.waitFor(() => expect(cache.isFetching()).toBe(0))
      await new Promise((resolve) => setTimeout(resolve, 0))
    })
  }

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    state.organization = { id: 'org-a' }
    state.organizationAppPermissions = ['read:apps']
    state.organizationMembersStatus = 'ready'
    state.permitted = true
    requests = []
    respond = async (request) => response(request, [{ id: 'one', name: 'current-app' }])
    axios.defaults.adapter = async (request) => {
      requests.push(request)
      return respond(request)
    }
    state.api = new ApiClient({ apiUrl: 'https://api.example.test/api' } as never, 'platform-token')
    cache = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } })
    host = document.createElement('div')
    root = createRoot(host)
  })

  afterEach(() => {
    act(() => root.unmount())
    cache.clear()
    vi.unstubAllEnvs()
    axios.defaults.adapter = adapter
    if (clipboard) Object.defineProperty(navigator, 'clipboard', clipboard)
    else Reflect.deleteProperty(navigator, 'clipboard')
  })

  it('keeps a late list response in its original organization after switching', async () => {
    let releaseA: (() => void) | undefined
    respond = (request) =>
      request.url === '/v1/org-a/apps'
        ? new Promise((resolve) => {
            releaseA = () => resolve(response(request, [{ id: 'a', name: 'app-a' }]))
          })
        : Promise.resolve(response(request, [{ id: 'b', name: 'app-b' }]))
    function List() {
      const apps = useAppsQuery()
      return <div>{apps.data?.map((app) => app.name).join(',') ?? 'loading'}</div>
    }
    render(<List />)
    await act(async () => {
      await vi.waitFor(() => expect(releaseA).toBeDefined())
    })
    state.organization = { id: 'org-b' }
    render(<List />)
    await act(async () => {
      await vi.waitFor(() => expect(cache.getQueryData(queryKeys.apps.list('org-b'))).toBeDefined())
    })
    await act(async () => {
      releaseA?.()
    })
    await settled()
    expect(host.textContent).toBe('app-b')
    expect(cache.getQueryData(queryKeys.apps.list('org-a'))).toEqual([{ id: 'a', name: 'app-a' }])
    expect(requests.map((request) => request.url)).toEqual(['/v1/org-a/apps', '/v1/org-b/apps'])
    expect(requests.every((request) => request.headers.Authorization === 'Bearer platform-token')).toBe(true)
  })

  it('withholds the previous app while a new environment loads', async () => {
    cache.setDefaultOptions({ queries: { retry: false, placeholderData: keepPreviousData } })
    const staging = Promise.withResolvers<void>()
    respond = async (request) => {
      const env = request.params.env
      if (env === 'staging') await staging.promise
      return response(request, { id: 'app-1', environment: env, status: 'draft', releases: [] })
    }
    function Detail() {
      const [, switchEnvironment] = useSearchParams()
      const { data } = useAppQuery('app-1')
      return <button onClick={() => switchEnvironment({ env: 'staging' })}>{data?.environment ?? 'loading'}</button>
    }
    render(<Detail />)
    await settled()
    const change = within(host).getByRole('button', { name: 'main' })
    await act(async () => change.click())
    expect(requests.at(-1)?.params).toEqual({ env: 'staging' })
    expect(host.textContent).toBe('loading')
    staging.resolve()
    await settled()
    expect(host.textContent).toBe('staging')
  })

  it('uses the explicit view endpoint and keeps the selected environment', async () => {
    respond = async (request) => response(request, { id: 'app-1', name: 'demo', status: 'draft', releases: [] })
    function Detail() {
      useAppQuery('app-1')
      return null
    }
    render(<Detail />, '/dashboard/apps/app-1?env=staging')
    await settled()
    expect(requests[0].url).toBe('/v1/org-a/apps/app-1/view')
    expect(requests[0].params).toEqual({ env: 'staging' })
  })

  it('invalidates only the organization which began a create even if the hook switches before completion', async () => {
    let create!: ReturnType<typeof useCreateApp>
    let release: (() => void) | undefined
    const created = { app: { id: 'new-app' }, prompt: 'boxlite app init --app demo' }
    respond = (request) =>
      new Promise((resolve) => {
        release = () => resolve(response(request, created))
      })
    cache.setQueryData(queryKeys.apps.list('org-a'), [])
    cache.setQueryData(queryKeys.apps.list('org-b'), [])
    function Create() {
      create = useCreateApp()
      return null
    }
    render(<Create />)
    let pending!: ReturnType<typeof create.mutateAsync>
    act(() => {
      pending = create.mutateAsync({ name: 'demo' })
    })
    await act(async () => {
      await vi.waitFor(() => expect(release).toBeDefined())
    })
    state.organization = { id: 'org-b' }
    render(<Create />)
    await act(async () => {
      release?.()
      await expect(pending).resolves.toEqual(created)
    })
    expect(requests.map(({ method, url }) => [method, url])).toEqual([['post', '/v1/org-a/apps']])
    expect(cache.getQueryState(queryKeys.apps.list('org-a'))?.isInvalidated).toBe(true)
    expect(cache.getQueryState(queryKeys.apps.list('org-b'))?.isInvalidated).toBe(false)
  })

  it.each(['draft', 'live'])('copies the %s App environment setup without issuing a key', async (status) => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    const prompt = 'boxlite app init --app demo --env staging'
    respond = async (request) =>
      response(request, {
        id: 'app-1',
        name: 'demo',
        status,
        environment: 'staging',
        releases: [],
        handoffPrompt: prompt,
      })
    function Detail() {
      const { data: app } = useAppQuery('app-1')
      return app ? <AgentHandoffPanel app={app} /> : null
    }
    render(<Detail />, '/dashboard/apps/app-1?env=staging')
    await settled()
    expect(host.textContent).toContain('1. Create an API key')
    expect(host.textContent).toContain('with permission to view and manage apps')
    expect(host.textContent).not.toContain('boxlite auth login')
    expect(host.querySelector('a[href="/dashboard/keys"]')?.textContent).toBe('API Keys')
    expect(host.querySelector('a[href="https://boxlite.ai/agent.applet.md"]')?.textContent).toBe('Applet agent guide')
    const copy = [...host.querySelectorAll('button')].find((button) => button.textContent === 'Copy')
    expect(copy).toBeDefined()
    act(() => copy!.click())
    expect(writeText).toHaveBeenCalledExactlyOnceWith(prompt)
    expect(requests.map(({ method, url, params }) => [method, url, params])).toEqual([
      ['get', '/v1/org-a/apps/app-1/view', { env: 'staging' }],
    ])
  })

  it.each(['missing organization', 'missing permission'])('does not request Apps with %s', async (reason) => {
    if (reason === 'missing organization') state.organization = null
    else state.permitted = false
    function List() {
      useAppsQuery()
      return null
    }
    render(<List />)
    await settled()
    expect(requests).toHaveLength(0)
  })

  it('copies database instructions for the displayed App and environment', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    respond = async (request) => response(request, { status: 'ready', host: 'db.local', name: 'demo', user: 'reader' })
    const app = { id: 'app-1', name: 'demo', environment: 'staging', database: { injectedInto: ['web'] } } as AppDetail
    render(
      <DatabaseTab app={app} section="connection" onSection={vi.fn()} onOpenDeployment={vi.fn()} />,
      '/dashboard/apps/app-1?env=staging',
    )
    await settled()
    const copy = [...host.querySelectorAll('button')].find((button) => button.textContent?.includes('for your agent'))!
    act(() => copy.click())
    const [instructions] = writeText.mock.calls[0]!
    expect(instructions).toContain('`boxlite app dev --app demo --env staging`')
    expect(instructions).toContain('`boxlite app psql --proxy --app demo --env staging`')
    expect(instructions).toContain('`boxlite app psql --app demo --env staging --query "select 1"`')
  })

  it('refuses creating an App without write permission before sending the request', async () => {
    state.permitted = false
    let create!: ReturnType<typeof useCreateApp>
    function Create() {
      create = useCreateApp()
      return null
    }
    render(<Create />)
    await act(async () => {
      await expect(create.mutateAsync({ name: 'demo' })).rejects.toThrow('permission')
    })
    expect(requests).toHaveLength(0)
  })

  it('scopes a pending folder deletion to its full path after navigating to the volume root', async () => {
    const removal = Promise.withResolvers<void>()
    respond = async (request) => {
      if (request.method === 'delete') {
        await removal.promise
        return response(request, { volume: 'data', path: '/reports/archive', removed: 'directory' })
      }
      const folders = request.params.path === '/' ? ['reports', 'archive'] : ['archive']
      return response(request, { entries: folders.map((name) => ({ name, type: 'dir' })) })
    }
    const volume = {
      name: 'data',
      mountPath: '/data',
      mode: 'rw',
      volumeName: 'shop-data',
      volumeId: null,
      sizeBytes: null,
      state: null,
    }
    render(
      <VolumeFilesSheet app={{ id: 'shop', environment: 'staging' } as AppDetail} volume={volume} onClose={vi.fn()} />,
      '/dashboard/apps/shop?env=staging',
    )
    await settled()
    const button = (name: string) => screen.getByRole<HTMLButtonElement>('button', { name })
    await act(async () => button('Open reports').click())
    await settled()
    await act(async () => button('Delete archive').click())
    expect(screen.getByText(/data:\/reports\/archive/)).toBeTruthy()
    await act(async () => button('Delete').click())
    await settled()
    expect(button('Delete archive').disabled).toBe(true)
    await act(async () => button('data').click())
    await settled()
    expect(button('Delete archive').disabled).toBe(false)
    await act(async () => removal.resolve())
    await settled()
    expect(requests.filter(({ method }) => method === 'delete')).toMatchObject([
      {
        url: '/v1/org-a/apps/shop/volumes/data/files',
        params: { env: 'staging', path: '/reports/archive', recursive: 1 },
      },
    ])
  })

  async function openDomainBinding() {
    render(
      <DomainsTab
        app={
          {
            id: 'app-one',
            environment: 'main',
            visibility: 'private',
            domains: { supported: true, target: null, list: [] },
          } as AppDetail
        }
      />,
    )
    await act(async () => within(host).getByRole('button', { name: 'Bind domain' }).click())
    return within(screen.getByRole('dialog')).getByRole<HTMLInputElement>('textbox')
  }

  it('retains the hostname and accepts a retry after a failed domain binding', async () => {
    respond = async () => {
      throw new Error('offline')
    }
    const input = await openDomainBinding()
    act(() => {
      fireEvent.change(input, { target: { value: 'held.example.test' } })
    })
    await act(async () => {
      fireEvent.keyDown(input, { key: 'Enter' })
    })
    await settled()
    expect(requests).toHaveLength(1)
    expect(screen.getByRole<HTMLInputElement>('textbox').value).toBe('held.example.test')
    respond = async (request) => response(request, { host: 'held.example.test' })
    await act(async () => {
      fireEvent.keyDown(input, { key: 'Enter' })
    })
    await settled()
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(requests).toHaveLength(2)
    expect(JSON.parse(requests[1].data)).toEqual({ host: 'held.example.test' })
  })

  it('does not repeat a pending domain binding on Enter', async () => {
    const pending = Promise.withResolvers<void>()
    respond = async (request) => {
      await pending.promise
      return response(request, { host: 'held.example.test' })
    }
    const input = await openDomainBinding()
    act(() => {
      fireEvent.change(input, { target: { value: 'held.example.test' } })
    })
    await act(async () => {
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
    })
    await act(async () => pending.resolve())
    expect(requests).toHaveLength(1)
  })

  it('binds an existing platform domain in the App environment without a BYOD verification flow', async () => {
    respond = async (request) =>
      response(request, {
        host: 'friendly.apps.example.test',
        env: 'main',
        status: 'active',
        records: [],
        verified_at: null,
      })
    const detail = {
      id: 'app-one',
      name: 'demo',
      environment: 'main',
      url: 'https://default.apps.example.test',
      visibility: 'private',
      activeRelease: null,
      domains: { supported: true, target: null, list: [] },
    } as AppDetail
    render(<DomainsTab app={detail} />)
    expect(host.textContent).toContain('Bringing your own domain is not available')
    expect(host.querySelector('a[href="/dashboard/domains"]')).not.toBeNull()
    await act(async () =>
      [...host.querySelectorAll<HTMLButtonElement>('button')]
        .find((button) => button.textContent === 'Bind domain')
        ?.click(),
    )
    const input = document.querySelector<HTMLInputElement>('[role="dialog"] input')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
        input,
        'friendly.apps.example.test',
      )
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    await act(async () =>
      [...document.querySelectorAll<HTMLButtonElement>('[role="dialog"] button')]
        .find((button) => button.textContent === 'Bind domain')
        ?.click(),
    )
    await settled()
    expect(requests[0].url).toBe('/v1/org-a/apps/app-one/domains')
    expect(JSON.parse(requests[0].data)).toEqual({ host: 'friendly.apps.example.test' })
    expect(requests[0].params).toEqual({ env: 'main' })
    expect(document.querySelector('[role="dialog"]')).toBeNull()
  })

  it('resets local forms when the organization changes', () => {
    function Form() {
      const [value, setValue] = useState('')
      return <button onClick={() => setValue('draft')}>{value || 'empty'}</button>
    }
    render(
      <OrganizationScope>
        <Form />
      </OrganizationScope>,
    )
    act(() => host.querySelector('button')?.click())
    expect(host.textContent).toBe('draft')
    state.organization = { id: 'org-b' }
    render(
      <OrganizationScope>
        <Form />
      </OrganizationScope>,
    )
    expect(host.textContent).toBe('empty')
  })

  it('returns to the App list when switching from another organization’s App detail', async () => {
    function Location() {
      return <span>{useLocation().pathname}</span>
    }
    render(
      <OrganizationScope>
        <Location />
      </OrganizationScope>,
      '/dashboard/apps/app-a',
    )
    expect(host.textContent).toBe('/dashboard/apps/app-a')
    state.organization = { id: 'org-b' }
    render(
      <OrganizationScope>
        <Location />
      </OrganizationScope>,
    )
    await act(async () => {})
    expect(host.textContent).toBe('/dashboard/apps')
  })

  function AppList() {
    useAppsQuery()
    return <button>New app</button>
  }

  function renderAppList() {
    render(
      <OrganizationScope>
        <AppList />
      </OrganizationScope>,
    )
  }

  it('waits for member permissions before loading Apps or showing management controls', async () => {
    state.organizationMembersStatus = 'loading'
    renderAppList()
    expect(host.querySelector('[role="status"]')?.textContent).toBe('Loading App permissions…')
    expect(host.querySelector('button')).toBeNull()
    expect(requests).toEqual([])

    state.organizationMembersStatus = 'ready'
    renderAppList()
    await settled()
    expect(host.querySelector('button')?.textContent).toBe('New app')
    expect(requests.map((request) => request.url)).toEqual(['/v1/org-a/apps'])
  })

  it('directs a member without read permission to their administrator in an invited organization', () => {
    state.permitted = false
    renderAppList()
    expect(host.querySelector('button')).toBeNull()
    expect(host.textContent).toContain('read permission')
    expect(host.textContent).not.toContain('New app')
    expect(requests).toEqual([])
  })

  it.each([
    ['/dashboard/apps', []],
    ['/dashboard/apps/app-one', ['write:apps']],
  ] as const)(
    'offers an application at %s without loading App data until the organization has a read grant',
    async (path, grants) => {
      state.organizationAppPermissions = [...grants]
      state.permitted = false
      let accept!: () => void
      respond = (request) =>
        new Promise((resolve) => {
          accept = () => resolve({ ...response(request, ''), status: 204 })
        })
      function Management() {
        useAppsQuery()
        useAppQuery('app-one')
        return <p>App management</p>
      }
      render(
        <OrganizationScope>
          <Management />
        </OrganizationScope>,
        path,
      )
      expect(host.querySelector('h1')?.textContent).toBe('Applet')
      expect(host.querySelector('a[href="https://boxlite.ai/agent.applet.md"]')?.textContent).toBe('Applet agent guide')
      expect(host.textContent).toContain('From insight to a cloud app.')
      expect(host.textContent).toContain('experimental feature')
      expect(host.textContent).toContain('the BoxLite team will contact you by email')
      expect(host.textContent).not.toContain('App management')
      expect(requests).toHaveLength(0)
      const button = host.querySelector('button')!
      expect(button.textContent).toBe('Get early access')
      await act(async () => button.click())
      await settled()
      expect(button.disabled).toBe(true)
      act(() => button.click())
      expect(requests).toHaveLength(1)
      expect(requests[0].method).toBe('post')
      expect(requests[0].url).toBe('/organizations/org-a/experimental-feature-requests')
      expect(JSON.parse(requests[0].data)).toEqual({ feature: 'App Hosting' })
      expect(requests[0].headers.Authorization).toBe('Bearer platform-token')
      await act(async () => accept())
      await settled()
      expect(host.querySelector('[role="status"]')?.textContent).toContain('Request sent')
      expect(host.querySelector('button')).toBeNull()
      expect(host.textContent).not.toContain('App management')
      expect(requests).toHaveLength(1)
    },
  )

  it('allows retry after an unconfirmed response and isolates late results across organizations', async () => {
    state.organizationAppPermissions = []
    state.permitted = false
    render(<OrganizationScope>App list</OrganizationScope>)
    await act(async () => host.querySelector('button')!.click())
    await settled()
    expect(host.querySelector('[role="alert"]')?.textContent).toContain('try again')
    let finish!: () => void
    respond = (request) =>
      new Promise((resolve) => {
        finish = () => resolve({ ...response(request, ''), status: 204 })
      })
    await act(async () => host.querySelector('button')!.click())
    state.organization = { id: 'org-b' }
    render(<OrganizationScope>App list</OrganizationScope>)
    await act(async () => finish())
    await settled()
    expect(host.querySelector('[role="status"]')).toBeNull()
    expect(host.querySelector('button')?.textContent).toBe('Get early access')
    respond = async (request) => ({ ...response(request, ''), status: 204 })
    await act(async () => host.querySelector('button')!.click())
    await settled()
    expect(host.querySelector('[role="status"]')?.textContent).toContain('Request sent')
    expect(requests.map((request) => request.url)).toEqual([
      '/organizations/org-a/experimental-feature-requests',
      '/organizations/org-a/experimental-feature-requests',
      '/organizations/org-b/experimental-feature-requests',
    ])
  })

  it('explains when the account has no contact email', async () => {
    state.organizationAppPermissions = []
    state.permitted = false
    respond = async (request) => {
      throw new AxiosError('Missing email', undefined, request, undefined, { ...response(request, {}), status: 422 })
    }
    render(<OrganizationScope>App list</OrganizationScope>)
    await act(async () => host.querySelector('button')!.click())
    await settled()
    expect(host.querySelector('[role="alert"]')?.textContent).toContain('Your account needs a contact email')
    expect(host.querySelector('[role="status"]')).toBeNull()
  })

  it('uses organization permissions for an early access link with a mock query in a non-mock build', () => {
    vi.stubEnv('VITE_ENABLE_MOCKING', 'false')
    state.organizationAppPermissions = []
    state.permitted = false
    render(
      <OrganizationScope>
        <button>New app</button>
      </OrganizationScope>,
      '/dashboard/apps?appHosting=enabled',
    )
    expect(host.querySelector('button')?.textContent).toBe('Get early access')
    expect(host.textContent).not.toContain('New app')
  })

  it('opens App details as soon as the requested read grant is available', async () => {
    state.organizationAppPermissions = []
    state.permitted = false
    respond = async (request) => ({ ...response(request, ''), status: 204 })
    const showDetails = () => render(<OrganizationScope>App details</OrganizationScope>, '/dashboard/apps/app-one')
    showDetails()
    await act(async () => host.querySelector('button')!.click())
    await settled()
    expect(host.querySelector('[role="status"]')?.textContent).toContain('Request sent')
    state.organizationAppPermissions = ['read:apps']
    state.permitted = true
    showDetails()
    expect(host.textContent).toBe('App details')
    expect(requests).toHaveLength(1)
  })
})
