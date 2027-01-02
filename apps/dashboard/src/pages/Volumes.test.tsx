// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { screen } from '@testing-library/dom'
import { OrganizationRolePermissionsEnum } from '@boxlite-ai/api-client'
import { BoxliteError } from '@/api/errors'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import Volumes from './Volumes'
import userEvent from '@testing-library/user-event'
import { toast } from 'sonner'

const READY_VOLUME = {
  id: 'f0f2f2b6-0b1e-4a1a-9c0a-1c2f3a4b5c6d',
  name: 'subtitle-models',
  state: 'ready',
  createdAt: new Date().toISOString(),
  lastUsedAt: null,
  storageBackend: 'standard',
}

// Stands in for the real form so the assertions can read what the page decided
// to hand it — whether it is open, and which volume it was told to mount.
vi.mock('@/components/Box/CreateBoxDialog', () => ({
  CreateBoxDialog: ({ open, prefillVolume }: { open?: boolean; prefillVolume?: string }) => (
    <div data-testid="create-box-dialog" data-open={String(!!open)} data-prefill-volume={prefillVolume} />
  ),
}))

// Each test sets the permissions its member holds.
const state = vi.hoisted(() => ({
  permissions: [] as string[],
  empty: false,
  loading: false,
  hasData: true,
  fetching: false,
  error: undefined as Error | undefined,
  refetch: vi.fn(),
  volumeState: 'ready',
  errorReason: undefined as string | undefined,
  storageBackend: 'standard',
  instance: undefined as string | undefined,
  capabilities: undefined as { object_storage_enabled?: boolean; filestore_enabled?: boolean } | undefined,
  capabilitiesLoading: false,
  capabilitiesFetching: false,
  capabilitiesError: false,
  capabilitiesRefetch: vi.fn(),
  createdVolume: undefined as Record<string, unknown> | undefined,
  createError: undefined as Error | undefined,
  createPending: false,
  pendingCreate: undefined as Promise<void> | undefined,
  deleteVolume: vi.fn(),
  secondVolume: false,
}))

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: 'org-1' },
    authenticatedUserHasPermission: (permission: string) => state.permissions.includes(permission),
  }),
}))
vi.mock('@/hooks/queries/useVolumesQuery', () => ({
  useVolumesQuery: () => ({
    data:
      !state.hasData || state.loading
        ? undefined
        : state.empty
          ? []
          : [
              {
                ...READY_VOLUME,
                state: state.volumeState,
                errorReason: state.errorReason,
                storageBackend: state.storageBackend,
                instance: state.instance,
              },
              ...(state.secondVolume ? [{ ...READY_VOLUME, id: 'second', name: 'second' }] : []),
            ],
    isLoading: state.loading,
    error: state.error,
    refetch: state.refetch,
    isFetching: state.loading || state.fetching,
  }),
}))
vi.mock('@/hooks/mutations/useCreateVolumeMutation', () => ({
  useCreateVolumeMutation: () => ({
    mutateAsync: vi.fn(async (variables: { volume: Record<string, unknown> }) => {
      if (state.createError) throw state.createError
      await state.pendingCreate
      state.createdVolume = variables.volume
    }),
    isPending: state.createPending,
  }),
}))
vi.mock('@/hooks/queries/useVolumeStorageCapabilities', () => ({
  useVolumeStorageCapabilities: () => ({
    data: state.capabilities,
    isLoading: state.capabilitiesLoading,
    isFetching: state.capabilitiesFetching,
    isError: state.capabilitiesError,
    refetch: state.capabilitiesRefetch,
  }),
}))
vi.mock('@/hooks/mutations/useDeleteVolumeMutation', () => ({
  useDeleteVolumeMutation: () => ({ mutateAsync: state.deleteVolume }),
}))
vi.mock('@/hooks/useVolumeWsSync', () => ({ useVolumeWsSync: () => undefined }))
vi.mock('@tanstack/react-query', () => ({
  useQueryClient: () => ({ setQueriesData: vi.fn(), invalidateQueries: vi.fn() }),
}))
vi.mock('sonner', () => ({ toast: { error: vi.fn(), success: vi.fn() } }))

/**
 * Finds a row action by its text label, matching both buttons and links.
 * Searches both element types because the "New Box" action was previously a link.
 */
function rowAction(label: string): HTMLElement | undefined {
  return Array.from(document.querySelectorAll<HTMLElement>('button, a')).find(
    (element) => element.textContent?.trim() === label,
  )
}

function inputText(label: string, value: string) {
  const input = document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!
  act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value)
    input.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

async function submitWithEnter() {
  const input = document.querySelector<HTMLInputElement>('input[aria-label="Volume name"]')!
  await act(async () => {
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }))
  })
}

function storageTrigger(): HTMLElement {
  return document.querySelector<HTMLElement>('[role="combobox"][aria-label="Volume storage"]')!
}

function selectedStorage(): string {
  return storageTrigger().textContent === 'Standard' ? 'standard' : 'performance'
}

async function selectStorage(value: string) {
  await act(async () =>
    storageTrigger().dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })),
  )
  const label = value === 'performance' ? 'Performance (Low-Latency IO) · Contact to apply' : 'Standard'
  const option = [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(
    (item) => item.textContent === label,
  )!
  expect(option).toBeDefined()
  await act(async () => option.click())
}

describe('Volumes row action "New Box"', () => {
  let root: Root | null = null

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
  })

  beforeEach(() => {
    vi.clearAllMocks()
    state.hasData = true
    state.fetching = false
    state.loading = false
    state.error = undefined
    state.empty = false
    state.volumeState = 'ready'
    state.errorReason = undefined
    state.storageBackend = 'standard'
    state.instance = undefined
    state.capabilities = { object_storage_enabled: true, filestore_enabled: false }
    state.capabilitiesLoading = false
    state.capabilitiesFetching = false
    state.capabilitiesError = false
    state.createdVolume = undefined
    state.createError = undefined
    state.createPending = false
    state.pendingCreate = undefined
    state.secondVolume = false
    state.permissions = [OrganizationRolePermissionsEnum.WRITE_VOLUMES, OrganizationRolePermissionsEnum.WRITE_BOXES]
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
    vi.unstubAllGlobals()
  })

  it('offers an in-place retry after the volume request fails', async () => {
    state.hasData = false
    state.error = new Error('unavailable')
    renderPage()
    const retry = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Retry')
    expect(retry).toBeDefined()
    await act(async () => retry?.click())
    expect(state.refetch).toHaveBeenCalledTimes(1)
  })

  it('retains cached volumes and disables retry only while refreshing', () => {
    renderPage()
    state.error = new Error('refresh failed')
    act(() => root!.render(<Volumes />))
    expect(document.body.textContent).toContain(READY_VOLUME.name)
    const retry = rowAction('Retry') as HTMLButtonElement
    expect(retry).toBeDefined()
    expect(retry.disabled).toBe(false)
    state.fetching = true
    act(() => root!.render(<Volumes />))
    expect(document.body.textContent).toContain(READY_VOLUME.name)
    expect(retry.disabled).toBe(true)
  })

  function renderPage() {
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(<Volumes />)
    })
  }

  it.each(['a', '.hidden'])('explains the volume name rules on %s', async (name) => {
    renderPage()
    await act(async () => rowAction('New Volume')?.click())
    inputText('Volume name', name)
    const input = document.querySelector('[aria-label="Volume name"]')
    const hint = document.getElementById(input?.getAttribute('aria-describedby') ?? '')
    expect(hint?.textContent ?? '').toMatch(/at least 2.*start with a letter or digit/i)
  })

  it('keeps a reopened Volume draft when the first creation finishes', async () => {
    const request = Promise.withResolvers<void>()
    state.pendingCreate = request.promise
    renderPage()
    await act(async () => screen.getByRole('button', { name: 'New Volume' }).click())
    inputText('Volume name', 'first')
    await act(async () => screen.getByRole('button', { name: 'Create' }).click())
    await act(async () => screen.getByRole('button', { name: 'Cancel' }).click())
    await act(async () => screen.getByRole('button', { name: 'New Volume' }).click())
    inputText('Volume name', 'second')
    await act(async () => request.resolve())
    expect(state.createdVolume?.name).toBe('first')
    expect(document.querySelector<HTMLInputElement>('[aria-label="Volume name"]')?.value).toBe('second')
  })

  it.each(['success', 'failure'])('preserves the next volume confirmation after %s', async (outcome) => {
    const request = Promise.withResolvers<void>()
    state.deleteVolume.mockReturnValueOnce(request.promise)
    state.permissions.push(OrganizationRolePermissionsEnum.DELETE_VOLUMES)
    state.secondVolume = true
    renderPage()
    await act(async () => screen.getByRole('button', { name: 'Delete subtitle-models' }).click())
    inputText('Confirm volume name', READY_VOLUME.name)
    await act(async () => screen.getByRole('button', { name: 'Delete' }).click())
    await act(async () => screen.getByRole('button', { name: 'Delete second' }).click())
    inputText('Confirm volume name', 'second')
    await act(async () => {
      if (outcome === 'success') request.resolve()
      else request.reject(new BoxliteError('Unavailable'))
    })
    expect(document.querySelector<HTMLInputElement>('[aria-label="Confirm volume name"]')?.value).toBe('second')
  })

  it('submits volume deletion only once with repeated Enter', async () => {
    const request = Promise.withResolvers<void>()
    state.deleteVolume.mockReturnValueOnce(request.promise)
    state.permissions.push(OrganizationRolePermissionsEnum.DELETE_VOLUMES)
    renderPage()
    await act(async () => screen.getByRole('button', { name: 'Delete subtitle-models' }).click())
    inputText('Confirm volume name', READY_VOLUME.name)
    const input = screen.getByLabelText('Confirm volume name')
    const enter = () =>
      act(async () => input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })))
    await enter()
    await enter()
    await act(async () => request.resolve())
    expect(state.deleteVolume).toHaveBeenCalledOnce()
  })

  it('records the Volume create action once when Enter submits the name', async () => {
    const user = userEvent.setup()
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    const button = rowAction('Create')!
    expect(button.getAttribute('data-console-action')).toBe('create_volume')
    const input = document.querySelector<HTMLInputElement>('[aria-label="Volume name"]')!
    await act(async () => {
      input.focus()
      await user.keyboard('{Enter}')
    })
    expect(toast.error).toHaveBeenCalledWith('Volume name is required')
    const clicks = vi.fn()
    button.addEventListener('click', clicks)
    await act(async () => user.type(input, 'sample'))
    await act(async () => user.keyboard('{Enter}'))
    expect(toast.success).toHaveBeenCalledTimes(1)
    expect(clicks).toHaveBeenCalledTimes(1)
  })

  it.each(['pending_delete', 'deleting', 'error', 'future_state'])(
    'keeps %s volume status and action safety visible',
    (volumeState) => {
      state.permissions.push(OrganizationRolePermissionsEnum.DELETE_VOLUMES)
      state.volumeState = volumeState
      state.errorReason = volumeState === 'error' ? 'Storage unavailable' : undefined
      renderPage()
      const deletion = document.querySelector<HTMLButtonElement>('[aria-label="Delete subtitle-models"]')!
      expect(deletion.disabled).toBe(volumeState !== 'error')
      expect(rowAction('New Box')).toBeUndefined()
      if (volumeState === 'error') expect(document.querySelector('[title="Storage unavailable"]')).not.toBeNull()
      if (volumeState.includes('delet')) expect(document.querySelector('[title^="Reclaiming"]')).not.toBeNull()
      expect(document.querySelector('.resource-status')?.textContent).toBe(
        volumeState.replaceAll('_', ' ').replace(/^./, (c) => c.toUpperCase()),
      )
    },
  )

  it('distinguishes volume loading and failure from successful empty data', () => {
    state.empty = true
    state.hasData = false
    state.error = new Error('unavailable')
    renderPage()
    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Could not load volumes')
    expect(document.body.textContent).not.toContain('No volumes yet')
    state.error = undefined
    state.loading = true
    act(() => root!.render(<Volumes />))
    expect(document.querySelector('[role="status"]')?.textContent).toContain('Loading volumes')
    expect(document.body.textContent).not.toContain('No volume matches')
  })

  it('keeps the filter and creation toolbar when no volumes exist', () => {
    state.empty = true
    renderPage()
    expect(document.querySelector('input[placeholder="Filter volumes…"]')).not.toBeNull()
    expect(rowAction('New Volume')).toBeDefined()
  })

  it('opens and cancels volume creation through the shared buttons', async () => {
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    expect(document.querySelector('input[aria-label="Volume name"]')).not.toBeNull()
    expect((rowAction('Create') as HTMLButtonElement).disabled).toBe(true)

    await act(async () => rowAction('Cancel')!.click())

    expect(document.querySelector('input[aria-label="Volume name"]')).toBeNull()
    expect(document.body.textContent).toContain(READY_VOLUME.name)
  })

  it('restores the volume list when clearing an unmatched filter', () => {
    renderPage()
    const input = document.querySelector<HTMLInputElement>('input[placeholder="Filter volumes…"]')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'no-match')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(document.body.textContent).not.toContain(READY_VOLUME.name)

    act(() => rowAction('Clear filter')!.click())

    expect(input.value).toBe('')
    expect(document.body.textContent).toContain(READY_VOLUME.name)
  })

  it('opens the create-box form on this page rather than linking away to a new tab', () => {
    renderPage()

    expect(document.querySelector('[data-testid="create-box-dialog"]')).toBeNull()
    // The regression this guards: the action used to be an anchor into
    // /boxes?createBox=1 with target="_blank", which threw away the list the
    // user was reading and started a second copy of the app.
    expect(document.querySelector('a[target="_blank"]')).toBeNull()

    const action = rowAction('New Box')
    expect(action).toBeDefined()

    act(() => {
      action?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })

    const dialog = document.querySelector('[data-testid="create-box-dialog"]')
    expect(dialog).not.toBeNull()
    expect(dialog?.getAttribute('data-open')).toBe('true')
  })

  it.each([false, true])('copies the volume id and reports clipboard failure (%s)', async (fails) => {
    const writeText = fails ? vi.fn().mockRejectedValue(new Error('denied')) : vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    renderPage()
    await act(async () => document.querySelector<HTMLButtonElement>('button[title="Copy volume ID"]')!.click())
    expect(writeText).toHaveBeenCalledWith(READY_VOLUME.id)
    expect(fails ? toast.error : toast.success).toHaveBeenCalledWith(
      fails ? 'Could not copy to clipboard' : 'Volume ID copied',
    )
    expect(fails ? toast.success : toast.error).not.toHaveBeenCalled()
  })

  it('requires the exact volume name before allowing deletion', () => {
    state.permissions.push(OrganizationRolePermissionsEnum.DELETE_VOLUMES)
    renderPage()
    act(() => document.querySelector<HTMLButtonElement>(`button[aria-label="Delete ${READY_VOLUME.name}"]`)!.click())
    const dialog = document.querySelector('[role="alertdialog"]')!
    const confirm = [...dialog.querySelectorAll('button')].find((button) => button.textContent === 'Delete')!
    expect(confirm.disabled).toBe(true)
    const input = dialog.querySelector<HTMLInputElement>('input[aria-label="Confirm volume name"]')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, READY_VOLUME.name)
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(confirm.disabled).toBe(false)
    act(() => [...dialog.querySelectorAll('button')].find((button) => button.textContent === 'Cancel')!.click())
    expect(document.querySelector('[role="alertdialog"]')).toBeNull()
  })

  it('clears a filter miss without treating the organization as empty', () => {
    renderPage()
    const input = document.querySelector<HTMLInputElement>('input[placeholder="Filter volumes…"]')!
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'missing')
      input.dispatchEvent(new Event('input', { bubbles: true }))
    })
    expect(document.body.textContent).toContain('No volume matches “missing”')
    expect(document.body.textContent).not.toContain('No volumes yet')
    act(() => rowAction('Clear filter')?.click())
    expect(input.value).toBe('')
    expect(document.body.textContent).toContain(READY_VOLUME.name)
    expect(rowAction('Clear filter')).toBeUndefined()
  })

  it('opens and cancels volume creation from the empty toolbar', () => {
    state.empty = true
    renderPage()
    act(() => rowAction('New Volume')?.click())
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain('Storage that outlives a box')
    expect(document.querySelector('input[aria-label="Volume name"]')).not.toBeNull()
    act(() => rowAction('Cancel')?.click())
    expect(document.querySelector('[role="dialog"]')).toBeNull()
  })

  it('hands the form the volume id, never the display name', () => {
    renderPage()

    act(() => {
      rowAction('New Box')?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })

    // A name is only unique inside one organization; the id is the selector
    // that cannot resolve to a different volume.
    const prefill = document.querySelector('[data-testid="create-box-dialog"]')?.getAttribute('data-prefill-volume')
    expect(prefill).toBe(READY_VOLUME.id)
    expect(prefill).not.toBe(READY_VOLUME.name)
  })

  // Creating a box takes WRITE_BOXES, not WRITE_VOLUMES. While this action was
  // a link to /boxes the dialog there was behind that check, so a
  // volumes-only member never reached a form; opening it in place must not
  // hand them one that 403s on submit.
  it('hides the action from a member who may write volumes but not boxes', () => {
    state.permissions = [OrganizationRolePermissionsEnum.WRITE_VOLUMES]
    renderPage()

    expect(rowAction('New Box')).toBeUndefined()
    expect(document.querySelector('[data-testid="create-box-dialog"]')).toBeNull()
    // The volume-scoped controls are still there — the row was not hidden
    // wholesale.
    expect(rowAction('New Volume')).toBeDefined()
  })
})

describe('Volumes storage selection', () => {
  let root: Root | null = null

  beforeAll(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
  })

  beforeEach(() => {
    vi.clearAllMocks()
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        unobserve() {}
        disconnect() {}
      },
    )
    HTMLElement.prototype.scrollIntoView = vi.fn()
    state.empty = false
    state.volumeState = 'ready'
    state.errorReason = undefined
    state.storageBackend = 'standard'
    state.instance = undefined
    state.capabilities = { object_storage_enabled: true, filestore_enabled: false }
    state.capabilitiesLoading = false
    state.capabilitiesFetching = false
    state.capabilitiesError = false
    state.createdVolume = undefined
    state.createError = undefined
    state.createPending = false
    state.permissions = [OrganizationRolePermissionsEnum.WRITE_VOLUMES]
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
    vi.unstubAllGlobals()
  })

  function renderPage() {
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(<Volumes />)
    })
  }

  it('defaults to standard storage and sends no implicit Filestore instance', async () => {
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    expect(selectedStorage()).toBe('standard')
    inputText('Volume name', 'shared-data')
    await act(async () => rowAction('Create')!.click())

    expect(state.createdVolume).toEqual({ name: 'shared-data', storageBackend: 'standard' })
    expect(toast.success).toHaveBeenCalledWith('Creating volume shared-data')
  })

  it('uses the themed storage selector and English latency copy', async () => {
    renderPage()
    await act(async () => rowAction('New Volume')!.click())

    expect(document.querySelector('select[aria-label="Volume storage"]')).toBeNull()
    expect(storageTrigger().classList.contains('console-input-surface')).toBe(true)
    await act(async () =>
      storageTrigger().dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })),
    )

    expect(document.querySelector('.console-floating-surface[role="listbox"]')).not.toBeNull()
    expect(document.querySelector('[role="listbox"]')?.textContent).toContain(
      'Performance (Low-Latency IO) · Contact to apply',
    )
  })

  it('keeps unconfigured Performance storage visible but disabled', async () => {
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    await act(async () =>
      storageTrigger().dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })),
    )

    const performanceOption = [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(
      (item) => item.textContent === 'Performance (Low-Latency IO) · Contact to apply',
    )!
    expect(performanceOption.getAttribute('aria-disabled')).toBe('true')
    expect(document.body.textContent).toContain('Performance storage is not configured on this deployment.')
  })

  it('creates a Performance volume through server assignment and immediate-ready copy', async () => {
    state.capabilities = { object_storage_enabled: true, filestore_enabled: true }
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    expect(selectedStorage()).toBe('standard')
    await selectStorage('performance')
    inputText('Volume name', 'nfs-data')
    await act(async () => rowAction('Create')!.click())

    expect(state.createdVolume).toEqual({ name: 'nfs-data', storageBackend: 'performance' })
    expect(Object.hasOwn(state.createdVolume!, 'instance')).toBe(false)
    expect(toast.success).toHaveBeenCalledWith('Created volume nfs-data')
    expect(document.body.textContent).not.toContain('It takes a few seconds to become ready.')
  })

  it('shows the detailed Filestore lookup error returned by the API', async () => {
    state.capabilities = { object_storage_enabled: true, filestore_enabled: true }
    state.createError = new BoxliteError(
      "Could not look up Filestore instance 'projects/boxlite-dev-project/locations/us-east5-a/instances/boxlite-dev-shared': GCP PERMISSION_DENIED: file.instances.get denied",
    )
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    await selectStorage('performance')
    inputText('Volume name', 'nfs-data')
    await act(async () => rowAction('Create')!.click())

    expect(toast.error).toHaveBeenCalledWith('Failed to create volume', {
      description: state.createError.message,
      action: undefined,
    })
  })

  it('starts with the only configured backend and disables creation without one', async () => {
    state.capabilities = { object_storage_enabled: false, filestore_enabled: true }
    renderPage()
    await act(async () => rowAction('New Volume')!.click())

    expect(selectedStorage()).toBe('performance')
    inputText('Volume name', 'nfs-data')
    await act(async () => rowAction('Create')!.click())
    expect(state.createdVolume).toEqual({ name: 'nfs-data', storageBackend: 'performance' })

    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''

    state.capabilities = { object_storage_enabled: false, filestore_enabled: false }
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    inputText('Volume name', 'unused')
    expect(rowAction('Create')!.hasAttribute('disabled')).toBe(true)
  })

  it('waits for backend capabilities before submitting', () => {
    state.capabilitiesLoading = true
    renderPage()
    act(() => rowAction('New Volume')?.click())
    inputText('Volume name', 'shared-data')

    expect(rowAction('Create')!.hasAttribute('disabled')).toBe(true)
  })

  it('resets storage to the default each time the dialog opens', async () => {
    state.capabilities = { object_storage_enabled: true, filestore_enabled: true }
    renderPage()
    act(() => rowAction('New Volume')?.click())
    await selectStorage('performance')
    act(() => rowAction('Cancel')?.click())

    act(() => rowAction('New Volume')?.click())
    expect(selectedStorage()).toBe('standard')
  })

  it('keeps Standard available when an older config omits the new capability fields', async () => {
    state.capabilities = { filestore_enabled: false }
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    inputText('Volume name', 'legacy-standard')
    await act(async () => rowAction('Create')!.click())

    expect(state.createdVolume).toEqual({ name: 'legacy-standard', storageBackend: 'standard' })
  })

  it.each([
    {
      name: 'capabilities are loading',
      arrange: () => {
        state.capabilitiesLoading = true
      },
    },
    {
      name: 'no backend is available',
      arrange: () => {
        state.capabilities = { object_storage_enabled: false, filestore_enabled: false }
      },
    },
    {
      name: 'capability discovery failed',
      arrange: () => {
        state.capabilities = undefined
        state.capabilitiesError = true
      },
    },
  ])('does not submit with Enter while $name', async ({ arrange }) => {
    arrange()
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    inputText('Volume name', 'must-not-create')
    await submitWithEnter()

    expect(state.createdVolume).toBeUndefined()
  })

  it('does not submit with Enter while creation is pending', async () => {
    state.createPending = true
    renderPage()
    await act(async () => rowAction('New Volume')!.click())
    inputText('Volume name', 'must-not-create')
    await submitWithEnter()

    expect(state.createdVolume).toBeUndefined()
  }, 30_000)

  it('distinguishes capability discovery failure from a disabled backend and retries it', async () => {
    state.capabilities = undefined
    state.capabilitiesError = true
    renderPage()
    await act(async () => rowAction('New Volume')!.click())

    expect(document.body.textContent).toContain('Could not load volume storage options')
    expect(document.body.textContent).not.toContain('Performance storage is not configured')
    await act(async () => rowAction('Retry')!.click())
    expect(state.capabilitiesRefetch).toHaveBeenCalledTimes(1)
  })

  it('does not label an unknown response storage backend as Standard', () => {
    state.storageBackend = '11184809'
    renderPage()

    expect(document.querySelector('.resource-list-row')?.textContent).toContain('Unknown')
    expect(document.querySelector('.resource-list-row')?.textContent).not.toContain('Standard')
  })

  it('shows only the storage backend', () => {
    state.storageBackend = 'performance'
    state.instance = 'boxlite-dev-shared'
    renderPage()

    expect(document.body.textContent).toContain('Performance')
    expect(document.body.textContent).not.toContain('boxlite-dev-shared')
  })
})
