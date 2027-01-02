// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { ApiClient } from '@/api/apiClient'
import AppDetailsPage from '@/components/apps/AppDetails'
import { LiveCard } from '@/components/apps/OverviewHero'
import { queryKeys } from '@/hooks/queries/queryKeys'
import AppsPage from '@/pages/Apps'
import { OrganizationRolePermissionsEnum } from '@boxlite-ai/api-client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, screen, within } from '@testing-library/dom'
import userEvent from '@testing-library/user-event'
import axios, { AxiosError, type AxiosResponse, type InternalAxiosRequestConfig } from 'axios'
import { act, type ComponentProps, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { Link, MemoryRouter, Route, Routes } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { AppDetail, AppEndUser, DeploymentDetail, EnvironmentSummary } from './types'

const state = vi.hoisted(() => ({ api: null as ApiClient | null, readOnly: false }))
vi.mock('@/hooks/useApi', () => ({ useApi: () => state.api }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: 'org-a', appHostingPermissions: ['read:apps'] },
    authenticatedUserHasPermission: (permission: OrganizationRolePermissionsEnum) =>
      !state.readOnly || permission === OrganizationRolePermissionsEnum.READ_APPS,
  }),
}))
vi.mock('@/lib/apps/download', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/apps/download')>()),
  AppImage: ({ path: _path, ...props }: ComponentProps<'img'> & { path: string }) => <img {...props} />,
}))

const APP_URL = 'https://demo.apps.example.test/'

function detail(url: string | null = null): AppDetail {
  return {
    id: 'demo',
    appId: 'app-one',
    name: 'demo',
    slug: 'demo',
    url,
    visibility: 'private',
    status: 'live',
    lastDeploy: { releaseId: '#1', at: '2026-11-18T00:00:00Z', by: 'user' },
    resources: { database: false, storage: 0, users: 0 },
    createdAt: '2026-11-18T00:00:00Z',
    environment: 'main',
    createdFrom: null,
    runtime: null,
    box: null,
    services: [],
    activeRelease: '#1',
    releases: [],
    activity: [],
    database: null,
    storages: [],
    secrets: [],
    variables: null,
    platformVariables: [],
    problems: [],
    statusDetail: null,
    deploying: null,
    schedules: [],
    liveVariables: null,
    metrics: null,
    preview: null,
    previewAttempt: null,
    handoffPrompt: 'boxlite app init --app demo',
    accessSource: 'manifest',
    specVersion: null,
    auth: {
      declared: true,
      providers: ['github'],
      protect: ['/*'],
      enforced: true,
      methods: [
        {
          provider: 'github',
          label: 'GitHub',
          status: 'ready',
          declared: true,
          redirectUri: 'https://api.example.test/api/apps/auth/callback/github',
          keys: 'shared',
          clientId: null,
          managedAvailable: true,
        },
      ],
      loginUrl: url ? `${url}.boxlite/auth/login` : null,
      users: 0,
      note: null,
    },
    domains: { supported: true, target: null, list: [] },
  }
}

describe('cloud App URL availability', () => {
  let root: Root
  let host: HTMLDivElement
  let cache: QueryClient
  let app: AppDetail
  let users: AppEndUser[]
  let actionResponse: Promise<AppDetail> | undefined
  let requests: InternalAxiosRequestConfig[]
  let viewStatus: number
  const adapter = axios.defaults.adapter
  const listApps = vi.fn(async () => [{ ...app, environments: 1 }])

  function render(path = '/dashboard/apps', children?: ReactNode) {
    act(() =>
      root.render(
        <QueryClientProvider client={cache}>
          <MemoryRouter initialEntries={[path]}>
            {children ?? (
              <Routes>
                <Route path="/dashboard/apps" element={<AppsPage />} />
                <Route path="/dashboard/apps/:appId" element={<AppDetailsPage />} />
              </Routes>
            )}
          </MemoryRouter>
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

  async function openMenu(trigger: HTMLElement) {
    await act(async () => {
      trigger.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 }))
      trigger.click()
    })
  }

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    )
    app = detail()
    users = []
    actionResponse = undefined
    state.readOnly = false
    requests = []
    viewStatus = 200
    axios.defaults.adapter = async (request) => {
      requests.push(request)
      if (viewStatus !== 200 && request.url?.endsWith('/view')) {
        const response = { config: request, data: {}, status: viewStatus, statusText: '', headers: {} }
        throw new AxiosError('Request failed', undefined, request, undefined, response)
      }
      let data: unknown
      if (request.url === '/v1/org-a/apps') data = await listApps()
      else if (request.url === '/v1/org-a/apps/deleted') data = []
      else if (request.url?.endsWith('/view')) data = app
      else if (request.url?.endsWith('/envs') && request.params?.view === 'dashboard')
        data = [
          { name: 'main', status: app.status, url: app.url, box: null, lastDeploy: app.lastDeploy, from: null },
        ] satisfies EnvironmentSummary[]
      else if (request.url?.endsWith('/auth')) data = { status: app.auth, users, events: [] }
      else if (request.url === '/v1/org-a/apps/demo/actions' && actionResponse) data = await actionResponse
      else throw new Error(`Unexpected request: ${request.method} ${request.url}`)
      return { config: request, data, status: 200, statusText: 'OK', headers: {} } satisfies AxiosResponse
    }
    state.api = new ApiClient({ apiUrl: 'https://api.example.test/api' } as never, 'platform-token')
    cache = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } })
    host = document.createElement('div')
    document.body.appendChild(host)
    root = createRoot(host)
  })

  afterEach(() => {
    act(() => root.unmount())
    cache.clear()
    axios.defaults.adapter = adapter
    document.body.innerHTML = ''
    vi.unstubAllGlobals()
    vi.unstubAllEnvs()
  })

  it('links back to the Applet list without repeating the app name', async () => {
    render('/dashboard/apps/demo')
    await settled()
    expect(screen.getByRole('link', { name: 'Applet' }).getAttribute('href')).toBe('/dashboard/apps')
    expect(screen.getAllByText(app.name)).toEqual([screen.getByRole('heading', { level: 1, name: app.name })])
  })

  it.each([
    [404, 'App not found'],
    [500, 'The app could not be loaded'],
  ])('names the requested app when loading fails with %s', async (status, message) => {
    viewStatus = status
    render('/dashboard/apps/missing-app')
    await settled()
    expect(screen.getByText(message)).toBeTruthy()
    expect(screen.getByText('missing-app')).toBeTruthy()
    if (status === 404) {
      expect(screen.getByRole('link', { name: 'Back to Applet' }).getAttribute('href')).toBe('/dashboard/apps')
    }
  })

  it('keeps the Applet filter mounted while the first count is unknown', async () => {
    render()
    const filter = host.querySelector<HTMLInputElement>('input[placeholder="Filter apps…"]')
    expect(filter?.parentElement?.textContent).toBe('—')
    expect(filter?.disabled).toBe(true)
    await settled()
    expect(host.querySelector('header input[aria-label="Filter apps"]')).toBe(filter)
    expect(filter?.disabled).toBe(false)
    expect(filter?.parentElement?.textContent).toBe('1')
  })

  it('clears an Applet filter miss without fetching the list again', async () => {
    render()
    await settled()
    const filter = screen.getByRole('textbox', { name: 'Filter apps' })
    act(() => {
      fireEvent.change(filter, { target: { value: 'other' } })
    })
    expect(filter.parentElement?.textContent).toBe('0')
    expect(host.textContent).toContain('No app matches')
    act(() => screen.getByRole('button', { name: 'Clear filter' }).click())
    expect(filter.parentElement?.textContent).toBe('1')
    expect(screen.getByRole('link', { name: 'Open demo' })).toBeTruthy()
    expect(requests.filter(({ url }) => url === '/v1/org-a/apps')).toHaveLength(1)
  })

  it('retries a failed first Applet read without showing transport details or a false empty state', async () => {
    listApps.mockRejectedValueOnce(new Error('transport detail'))
    render()
    await settled()
    expect(host.textContent).not.toContain('transport detail')
    expect(screen.getByRole('alert').textContent).toContain('Could not load apps')
    expect(host.textContent).not.toContain('Create your first app')
    expect(screen.getByRole('textbox', { name: 'Filter apps' }).hasAttribute('disabled')).toBe(true)
    act(() => screen.getByRole('button', { name: 'Retry' }).click())
    await settled()
    expect(screen.getByRole('link', { name: 'Open demo' })).toBeTruthy()
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it.each(['populated', 'filtered', 'empty'])('keeps %s Applet results on refresh failure', async (result) => {
    if (result === 'empty') listApps.mockResolvedValueOnce([])
    render()
    await settled()
    if (result === 'filtered') {
      const filter = screen.getByRole('textbox', { name: 'Filter apps' })
      act(() => {
        fireEvent.change(filter, { target: { value: 'other' } })
      })
    }
    listApps.mockRejectedValueOnce(new Error('refresh detail'))
    await act(async () => cache.refetchQueries({ queryKey: queryKeys.apps.list('org-a') }))
    await settled()
    expect(screen.getByRole('alert').textContent).toContain('Could not refresh apps')
    expect(host.textContent).not.toContain('refresh detail')
    if (result === 'empty') {
      expect(screen.getByRole('heading', { name: 'Create your first app' })).toBeTruthy()
      expect(screen.getAllByRole('button', { name: 'New app' })).toHaveLength(1)
    } else {
      if (result === 'filtered') act(() => screen.getByRole('button', { name: 'Clear filter' }).click())
      expect(screen.getByRole('link', { name: 'Open demo' })).toBeTruthy()
    }
    act(() => screen.getByRole('button', { name: 'Retry' }).click())
    await settled()
    expect(screen.queryByRole('alert')).toBeNull()
    expect(screen.getByRole('link', { name: 'Open demo' })).toBeTruthy()
  })

  it('lets a reader open the Applet from its card menu without granting delete access', async () => {
    state.readOnly = true
    render()
    await settled()
    await openMenu(within(screen.getByRole('article')).getByRole('button', { name: 'More' }))
    expect(screen.getByRole('menuitem', { name: 'Delete' }).getAttribute('aria-disabled')).toBe('true')
    await act(async () => screen.getByRole('menuitem', { name: 'Open app page' }).click())
    await settled()
    expect(screen.getByRole('heading', { name: 'demo' })).toBeTruthy()
    expect(requests.some(({ url }) => url === '/v1/org-a/apps/demo/view')).toBe(true)
  })

  it('returns focus to the Applet menu when deletion is cancelled', async () => {
    const user = userEvent.setup()
    render()
    await settled()
    const trigger = within(screen.getByRole('article')).getByRole('button', { name: 'More' })
    await openMenu(trigger)
    await act(async () => user.click(screen.getByRole('menuitem', { name: 'Delete' })))
    const dialog = screen.getByRole('alertdialog', { name: 'Delete demo?' })
    await act(async () => user.click(within(dialog).getByRole('button', { name: 'Cancel' })))
    await settled()
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(document.activeElement).toBe(trigger)
    expect(requests.every(({ method }) => method === 'get')).toBe(true)
  })

  it('expands a service with Space and keeps Restart a separate action', async () => {
    const user = userEvent.setup()
    app.services = [
      {
        name: 'web',
        command: ['node', 'server.js'],
        exposed: true,
        state: 'running',
        health: 'healthy',
        restarts: 0,
        recentErrors: [],
      },
    ]
    render('/dashboard/apps/demo?tab=deployments&section=services')
    await settled()
    const toggle = screen.getByRole('button', { name: /web/, expanded: false })
    await act(async () => {
      toggle.focus()
      await user.keyboard(' ')
    })
    expect(toggle.getAttribute('aria-expanded')).toBe('true')
    expect(screen.getByText('node server.js')).toBeTruthy()
    expect(toggle.contains(screen.getByRole('button', { name: 'Restart' }))).toBe(false)
  })

  it('shows the health warning and recent errors for an unhealthy service on load', async () => {
    app.services = [
      {
        name: 'web',
        command: ['node', 'server.js'],
        exposed: true,
        state: 'running',
        health: 'unhealthy',
        restarts: 1,
        recentErrors: ['GET /health returned 503'],
      },
    ]
    render('/dashboard/apps/demo?tab=deployments&section=services')
    await settled()
    expect(screen.getByText('Failing health check').getAttribute('data-field')).toBe('Health')
    expect(screen.getByRole('button', { name: 'web', expanded: true })).toBeTruthy()
    expect(screen.getByText('GET /health returned 503')).toBeTruthy()
  })

  it.each(['failed', 'running'] as const)('labels the compact fields for a %s deployment step', async (status) => {
    const failed = status === 'failed'
    const startedAt = app.createdAt
    const finishedAt = failed ? '2026-11-18T00:00:01.200Z' : null
    cache.setQueryData([...queryKeys.apps.detail('org-a', app.id, app.environment), 'deployment', 2], {
      id: '#2',
      number: 2,
      createdAt: startedAt,
      startedAt,
      finishedAt,
      by: 'console',
      status: failed ? 'failed' : 'building',
      rollback: { possible: false },
      rollbackTo: null,
      changeSet: { infrastructure: [], configuration: [], code: null },
      timeline: [
        { name: 'install', status: 'skipped', ms: null, detail: null, startedAt: null, finishedAt: null },
        { name: 'build', status, ms: failed ? 1200 : null, detail: failed ? 'Exit 1' : null, startedAt, finishedAt },
      ],
      log: [],
    } satisfies Partial<DeploymentDetail>)
    render('/dashboard/apps/demo?tab=deployments&deployment=2')
    await settled()
    const row = screen.getByTestId('step-build')
    expect(within(row).getByText(failed ? 'Failed' : 'Running')).toBeTruthy()
    expect(within(row).getByTitle(startedAt).getAttribute('data-field')).toBe('Started')
    const duration = row.querySelector('[data-field="Duration"]')?.textContent
    expect(duration).toEqual(failed ? '1.2 s' : expect.stringMatching(/^\d/))
    expect(row.querySelector('[data-field="Detail"]')?.textContent).toBe(failed ? 'Exit 1' : undefined)
    const skipped = screen.getByTestId('step-install')
    expect(within(skipped).getByText('Skipped')).toBeTruthy()
    const start = skipped.querySelector('[data-field="Started"]')
    expect(start?.textContent).toBe('—')
    expect(start?.hasAttribute('title')).toBe(false)
    expect(skipped.querySelector('[data-field="Duration"]')?.textContent).toBe('—')
  })

  it('opens the first Applet form without creating anything until submission', async () => {
    listApps.mockResolvedValueOnce([])
    render()
    await settled()
    await act(async () => screen.getByRole('button', { name: 'New app' }).click())
    const dialog = within(screen.getByRole('dialog', { name: 'New app' }))
    expect(dialog.getByRole('textbox', { name: 'Name' })).toBeTruthy()
    expect(dialog.getByRole('button', { name: 'Start building' }).hasAttribute('disabled')).toBe(true)
    await act(async () => dialog.getByRole('button', { name: 'Cancel' }).click())
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(requests.every(({ method }) => method === 'get')).toBe(true)
  })

  it('explains why a reader cannot create the first Applet', async () => {
    state.readOnly = true
    listApps.mockResolvedValueOnce([])
    render()
    await settled()
    expect(screen.getByRole('heading', { name: 'Create your first app' })).toBeTruthy()
    expect(screen.getByText('You need App write permission to create Apps.')).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'New app' })).toBeNull()
  })

  it.each([
    { mocking: 'false', url: null },
    { mocking: 'true', url: APP_URL },
  ])('an invited reader follows an App card with mocking=$mocking and URL $url', async ({ mocking, url }) => {
    vi.stubEnv('VITE_ENABLE_MOCKING', mocking)
    app = detail(url)
    render()
    await settled()
    expect(host.querySelector('h1')?.textContent).toBe('Applet')
    const guide = host.querySelector('header a[href="https://boxlite.ai/agent.applet.md"]')
    expect(guide?.textContent).toBe('Applet agent guide')
    expect(host.textContent).toContain('New app')
    const link = host.querySelector<HTMLAnchorElement>('a[aria-label="Open demo"]')!
    expect(link.getAttribute('href')).toBe('/dashboard/apps/demo')
    expect(host.querySelector('[aria-label="Open app demo in a new tab"]') !== null).toBe(!!url)
    expect(link.closest('article')?.textContent).toContain(url ? 'demo.apps.example.test' : 'URL unavailable')
    await act(async () => link.click())
    await settled()
    expect(host.querySelector('h1')?.textContent).toBe('demo')
    expect(host.textContent).toContain('Keep building with your agent')
    expect(host.querySelector('button[title="Copy URL"]') !== null).toBe(!!url)
    expect([...host.querySelectorAll('button')].some((button) => button.textContent?.includes('Open app'))).toBe(!!url)
    expect(requests.map(({ method, url }) => `${method} ${url}`).sort()).toEqual([
      'get /v1/org-a/apps',
      'get /v1/org-a/apps/deleted',
      'get /v1/org-a/apps/demo/envs',
      'get /v1/org-a/apps/demo/view',
    ])
  })

  it('opens the linked App and environment immediately for an invited reader', async () => {
    render('/dashboard/apps/demo?env=staging')
    await settled()
    expect(host.querySelector('h1')?.textContent).toBe('demo')
    expect(requests.find((request) => request.url === '/v1/org-a/apps/demo/view')?.params).toEqual({ env: 'staging' })
  })

  it('keeps Domains management available without a primary URL or copy/open controls', async () => {
    render('/dashboard/apps/demo?tab=domains')
    await settled()
    expect(host.textContent).toContain('Available after the first deploy')
    expect([...host.querySelectorAll('button')].some((button) => button.textContent === 'Bind domain')).toBe(true)
    expect(host.querySelector('button[title="Copy URL"]')).toBeNull()
    expect([...host.querySelectorAll('button')].some((button) => button.textContent?.includes('Open app'))).toBe(false)
    expect(requests.every(({ method }) => method === 'get')).toBe(true)
  })

  it.each([null, `${APP_URL}.boxlite/auth/login`])(
    'offers Test login only with an actual login URL: %s',
    async (loginUrl) => {
      app = detail(APP_URL)
      app.auth.loginUrl = loginUrl
      render('/dashboard/apps/demo?tab=auth&section=methods')
      await settled()
      const login = [...host.querySelectorAll<HTMLAnchorElement>('a')].find((link) =>
        link.textContent?.includes('Test login'),
      )
      expect(login !== undefined).toBe(!!loginUrl)
      if (loginUrl) expect(login!.href).toBe(loginUrl)
      expect(host.querySelector('[aria-label="Auth settings"]')).not.toBeNull()
    },
  )

  it('keeps Auth settings open and restores the gear when a refresh changes the default section', async () => {
    render('/dashboard/apps/demo?tab=auth')
    await settled()
    const gear = () => screen.getByRole('button', { name: 'Auth settings' })
    await act(async () => gear().click())
    const dialog = screen.getByRole('dialog', { name: 'Auth settings' })
    users = [
      {
        id: 'one',
        email: null,
        name: 'Alice',
        provider: 'github',
        firstSeen: null,
        lastSeen: null,
        sessions: 1,
        blocked: false,
      },
    ]
    await act(async () => cache.invalidateQueries())
    await settled()
    expect(host.textContent).toContain('Alice')
    expect(dialog.contains(document.activeElement)).toBe(true)
    await act(async () => userEvent.keyboard('{Escape}'))
    await vi.waitFor(() => expect(document.activeElement).toBe(gear()))
  })

  it('keeps sign-in times and session actions with the right user when filtering', async () => {
    const firstSeen = new Date(Date.now() - 3_600_000).toISOString()
    const lastSeen = new Date().toISOString()
    users = [
      {
        id: 'one',
        email: 'alice@example.test',
        name: null,
        provider: 'github',
        firstSeen,
        lastSeen,
        sessions: 2,
        blocked: false,
      },
      {
        id: 'two',
        email: null,
        name: 'Bob',
        provider: 'google',
        firstSeen: null,
        lastSeen: null,
        sessions: 0,
        blocked: true,
      },
    ]
    render('/dashboard/apps/demo?tab=auth&section=users')
    await settled()
    const list = within(screen.getByRole('region', { name: 'Users' }))
    expect(list.getByText('alice@example.test')).toBeTruthy()
    expect(list.getByText('github')).toBeTruthy()
    expect(list.getByText('1h ago')).toBeTruthy()
    expect(list.getByText('just now')).toBeTruthy()
    expect(list.getByRole('button', { name: 'Sign out' })).toBeTruthy()
    act(() => {
      fireEvent.change(list.getByRole('textbox'), { target: { value: 'bob' } })
    })
    expect(list.queryByText('alice@example.test')).toBeNull()
    expect(list.getByText('Bob')).toBeTruthy()
    expect(list.getByText('google')).toBeTruthy()
    expect(list.getAllByText('—')).toHaveLength(2)
    expect(list.queryByRole('button', { name: 'Sign out' })).toBeNull()
    expect(list.getByRole('button', { name: 'Unblock' })).toBeTruthy()
  })

  it('isolates a variable draft when navigating to a cached environment', async () => {
    app.variables = { LOG_LEVEL: 'info' }
    cache.setQueryData(queryKeys.apps.detail('org-a', app.id, 'staging'), { ...app, environment: 'staging' })
    render(
      '/dashboard/apps/demo?tab=variables',
      <>
        <Link to="?tab=variables&env=staging">Visit staging</Link>
        <Routes>
          <Route path="/dashboard/apps/:appId" element={<AppDetailsPage />} />
        </Routes>
      </>,
    )
    await settled()
    act(() => screen.getByRole('button', { name: 'Edit' }).click())
    act(() => {
      fireEvent.change(screen.getByLabelText('Variable value'), { target: { value: 'private-draft' } })
    })
    await act(async () => screen.getByText('Visit staging').click())
    await settled()
    expect(screen.queryByLabelText('Variable value')).toBeNull()
    expect(screen.getByText('info')).toBeTruthy()
  })

  it('keeps variable actions separate from editing and discards canceled changes', async () => {
    app.variables = { LOG_LEVEL: 'info' }
    render('/dashboard/apps/demo?tab=variables')
    await settled()
    await openMenu(screen.getByRole('button', { name: 'Actions for LOG_LEVEL' }))
    await act(async () => screen.getByRole('menuitem', { name: 'Remove' }).click())
    const dialog = within(screen.getByRole('dialog', { name: 'Remove LOG_LEVEL from main?' }))
    await act(async () => dialog.getByRole('button', { name: 'Cancel' }).click())
    expect(screen.queryByRole('textbox', { name: 'Variable value' })).toBeNull()
    act(() => screen.getByRole('button', { name: 'Edit' }).click())
    expect(screen.getByRole('textbox', { name: 'Variable name' }).hasAttribute('disabled')).toBe(true)
    const value = screen.getByRole<HTMLInputElement>('textbox', { name: 'Variable value' })
    const save = screen.getByRole<HTMLButtonElement>('button', { name: 'Save and deploy' })
    expect(value.value).toBe('info')
    expect(save.disabled).toBe(true)
    act(() => {
      fireEvent.change(value, { target: { value: 'debug' } })
    })
    expect(save.disabled).toBe(false)
    act(() => screen.getByRole('button', { name: 'Cancel' }).click())
    expect(screen.getByText('info')).toBeTruthy()
    expect(requests.every(({ method }) => method === 'get')).toBe(true)
  })

  it('can remove a missing secret reference without exposing a value editor or changing platform variables', async () => {
    const removal = Promise.withResolvers<AppDetail>()
    actionResponse = removal.promise
    app.variables = {}
    app.secrets = [{ name: 'API_KEY', from: 'app/service', inject: 'env', usedBy: ['worker'], present: false }]
    app.platformVariables = [{ name: 'PORT', value: '8080', kind: 'Service port' }]
    render('/dashboard/apps/demo?tab=variables')
    await settled()
    expect(screen.getByText('Missing')).toBeTruthy()
    expect(screen.getByText('Secret · app/service no longer exists')).toBeTruthy()
    expect(screen.getByText('worker')).toBeTruthy()
    act(() => screen.getByText('•••••• from app/service').click())
    expect(screen.queryByRole('button', { name: 'Edit' })).toBeNull()
    expect(screen.queryByRole('textbox', { name: 'Variable value' })).toBeNull()
    await openMenu(screen.getByRole('button', { name: 'Actions for API_KEY' }))
    await act(async () => screen.getByRole('menuitem', { name: 'Remove' }).click())
    const dialog = within(screen.getByRole('dialog', { name: 'Remove API_KEY from main?' }))
    expect(requests.every(({ method }) => method === 'get')).toBe(true)
    await act(async () => dialog.getByRole('button', { name: 'Remove and deploy' }).click())
    const writes = requests.filter(({ method }) => method !== 'get')
    expect(writes).toMatchObject([{ method: 'post', url: '/v1/org-a/apps/demo/actions', params: { env: 'main' } }])
    expect(JSON.parse(writes[0].data)).toEqual({ type: 'removeSecret', name: 'API_KEY' })
    expect(screen.getByText('API_KEY')).toBeTruthy()
    app = { ...app, secrets: [] }
    await act(async () => removal.resolve(app))
    await settled()
    expect(screen.queryByText('API_KEY')).toBeNull()
    expect(screen.getByText('8080')).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Actions for PORT' })).toBeNull()
  })

  it('shows an environment without a URL in the switcher', async () => {
    render('/dashboard/apps/demo?tab=auth&section=methods')
    await settled()
    const switcher = host.querySelector<HTMLButtonElement>('button[aria-label^="Switch environment"]')!
    expect(switcher.getAttribute('aria-label')).toContain('main')
    await act(async () => switcher.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 })))
    const environment = [...document.querySelectorAll('[role="menuitem"]')].find((item) =>
      item.textContent?.includes('main'),
    )
    expect(environment?.textContent).toContain('URL unavailable')
  })

  it('keeps an existing preview static when its environment has no URL', () => {
    app.preview = { src: '/apps/demo/preview', capturedAt: '2026-11-18T00:00:00Z', releaseId: '#1' }
    render('/dashboard/apps/demo', <LiveCard app={app} active={null} failing={false} onGoTo={() => undefined} />)
    const preview = host.querySelector('img[alt="demo at #1"]')!
    expect(preview).not.toBeNull()
    expect(preview.closest('button')).toBeNull()
    expect(host.querySelector('button[title="Copy URL"]')).toBeNull()
    expect(host.querySelector('button[title="Take a new picture"]')).toBeNull()
  })
})
