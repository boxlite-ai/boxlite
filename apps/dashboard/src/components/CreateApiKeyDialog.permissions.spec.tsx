// @vitest-environment jsdom
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CreateApiKeyPermissionsEnum as P, CreateApiKeyProxyPermissionsEnum as Proxy } from '@boxlite-ai/api-client'
import type { ResourcePermission } from '@/lib/resource-permissions'
import { CreateApiKeyDialog } from './CreateApiKeyDialog'

const mocks = vi.hoisted(() => ({ create: vi.fn() }))
vi.mock('@/hooks/mutations/useCreateApiKeyMutation', () => ({
  useCreateApiKeyMutation: () => ({ mutateAsync: mocks.create }),
}))
vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
let root: Root
const ordinary = Object.values(P).filter((p) => p !== P.UNKNOWN_DEFAULT_OPEN_API && p !== P.WRITE_WEBHOOKS)
const all = [P.WRITE_BOXES, P.DELETE_BOXES, P.WRITE_MEMBERS]
function button(text: string) {
  return [...document.querySelectorAll('button')].find((b) => b.textContent?.trim() === text)!
}
async function render(permissions: ResourcePermission[] = all, organizationId = 'org-1') {
  await act(async () =>
    root.render(<CreateApiKeyDialog organizationId={organizationId} apiUrl="" availablePermissions={permissions} />),
  )
}
async function open() {
  await act(async () => button('New API key').click())
  const input = document.querySelector('input')!
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, 'agent')
    input.dispatchEvent(new Event('input', { bubbles: true }))
  })
}
async function submit() {
  await act(async () =>
    document.querySelector('form')!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })),
  )
}
beforeEach(() => {
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  Element.prototype.scrollIntoView = vi.fn()
  Element.prototype.hasPointerCapture = vi.fn(() => false)
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  mocks.create.mockReset().mockResolvedValue({ value: 'test-secret', permissions: [P.WRITE_BOXES] })
  const host = document.createElement('div')
  document.body.append(host)
  root = createRoot(host)
})
afterEach(() => {
  act(() => root.unmount())
  document.body.innerHTML = ''
})
describe('API key permission contract', () => {
  it('requires explicit proxy grants and drops them when access is revoked', async () => {
    await render([P.WRITE_BOXES, Proxy.READ_PROXIES, Proxy.WRITE_PROXIES, Proxy.DELETE_PROXIES])
    await open()
    expect(document.querySelector('[aria-label="Access preset"]')?.textContent).toBe('All standard permissions')
    await act(async () => button('Adjust permissions').click())
    const read = document.querySelector<HTMLButtonElement>('[id$="-read:proxies"]')
    const write = document.querySelector<HTMLButtonElement>('[id$="-write:proxies"]')
    const remove = document.querySelector<HTMLButtonElement>('[id$="-delete:proxies"]')
    if (!read || !write || !remove) throw new Error('Missing proxy permission checkboxes')
    expect(read.getAttribute('aria-checked')).toBe('false')
    expect(write.getAttribute('aria-checked')).toBe('false')
    expect(remove.getAttribute('aria-checked')).toBe('false')
    await act(async () => read.click())
    await act(async () => write.click())
    await act(async () => remove.click())
    await render([P.WRITE_BOXES, Proxy.WRITE_PROXIES])
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES, Proxy.WRITE_PROXIES])
  })

  it('excludes webhook management when returning to the standard preset after manual opt-in', async () => {
    await render(Object.values(P))
    await open()
    expect(document.querySelector('[aria-label="Access preset"]')?.textContent).toBe('All standard permissions')
    await act(async () => button('Adjust permissions').click())
    const webhook = document.querySelector<HTMLButtonElement>('[id$="-write:webhooks"]')
    await act(async () => webhook?.click())
    expect(webhook?.getAttribute('aria-checked')).toBe('true')
    await chooseAccess('All standard permissions')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual(ordinary)
  })
  it('clears an explicit webhook selection when the owner loses grant access', async () => {
    await render([P.WRITE_BOXES, P.WRITE_WEBHOOKS])
    await open()
    await act(async () => button('Adjust permissions').click())
    const webhook = document.querySelector<HTMLButtonElement>('[id$="-write:webhooks"]')!
    await act(async () => webhook.click())
    expect(webhook.getAttribute('aria-checked')).toBe('true')
    await render([P.WRITE_BOXES])
    expect(document.querySelector('[aria-label="Webhooks"]')).toBeNull()
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES])
  })
  it('labels each previously hidden grant and lets the owner remove it before creation', async () => {
    await render(Object.values(P))
    await open()
    await act(async () => button('Adjust permissions').click())

    const newlyVisibleGrants = [
      ['Manage legacy templates', P.WRITE_TEMPLATES],
      ['Delete legacy templates', P.DELETE_TEMPLATES],
      ['View audit logs', P.READ_AUDIT_LOGS],
    ] as const
    for (const [label, permission] of newlyVisibleGrants) {
      const checkboxLabel = [...document.querySelectorAll('label')].find((item) => item.textContent === label)
      expect(checkboxLabel?.htmlFor).toContain(permission)
      const checkbox = document.getElementById(checkboxLabel!.htmlFor)!
      const group = checkbox.closest('details')!
      if (!group.open) await act(async () => group.querySelector('summary')!.click())
      expect(checkbox.getAttribute('aria-checked')).toBe('true')
      await act(async () => checkbox.click())
      expect(checkbox.getAttribute('aria-checked')).toBe('false')
    }

    await submit()
    const removedPermissions = new Set<P>(newlyVisibleGrants.map(([, permission]) => permission))
    expect(mocks.create.mock.calls[0][0].permissions).toEqual(ordinary.filter((p) => !removedPermissions.has(p)))
  })
  it('sets a finite thirty-day expiry', async () => {
    await render([P.WRITE_BOXES])
    await open()
    const before = Date.now()
    await submit()
    const expiresAt = mocks.create.mock.calls[0][0].expiresAt
    expect(expiresAt).toBeInstanceOf(Date)
    expect(expiresAt.getTime()).toBeGreaterThanOrEqual(before + 30 * 86400000)
    expect(expiresAt.getTime()).toBeLessThanOrEqual(Date.now() + 30 * 86400000)
  })
  it('grants only the available subset when Box operations cannot be granted', async () => {
    await render([P.READ_APPS])
    await open()
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.READ_APPS])
  })
  it('discards a secret returned after the organization changes', async () => {
    let resolve!: (value: unknown) => void
    mocks.create.mockImplementation(
      () =>
        new Promise((r) => {
          resolve = r
        }),
    )
    await render()
    await open()
    await submit()
    await render(all, 'org-2')
    await act(async () => resolve({ value: 'old-org-secret' }))
    expect(document.body.textContent).not.toContain('old-org-secret')
  })
  it('keeps a failed request draft and sends the exact custom subset on retry', async () => {
    mocks.create.mockRejectedValueOnce({ response: { status: 400 } })
    await render([P.WRITE_BOXES, P.DELETE_BOXES])
    await open()
    await act(async () => button('Adjust permissions').click())
    const checkbox = (label: string) =>
      document.getElementById(
        [...document.querySelectorAll('label')].find((l) => l.textContent?.startsWith(label))!.htmlFor,
      )!
    await act(async () => checkbox('Operate boxes').click())
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.DELETE_BOXES])
    expect(document.querySelector('input')!.value).toBe('agent')
    expect(document.body.textContent).toContain('The key could not be created')
    await submit()
    expect(mocks.create.mock.calls[1][0].permissions).toEqual([P.DELETE_BOXES])
  })
  it('blocks revoked selections instead of silently changing the request', async () => {
    await render()
    await open()
    await render([P.WRITE_MEMBERS])
    await submit()
    expect(mocks.create).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain('no longer available')
  })
  it('keeps the draft grants when a membership refresh adds permissions', async () => {
    await render([P.READ_APPS])
    await open()
    await render([P.READ_APPS, P.WRITE_APPS])
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('Custom access')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.READ_APPS])
  })
  it('does not issue two requests for simultaneous submissions', async () => {
    mocks.create.mockImplementation(() => new Promise(() => {}))
    await render()
    await open()
    await act(async () => {
      const form = document.querySelector('form')!
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    })
    expect(mocks.create).toHaveBeenCalledTimes(1)
  })
  it('discards a secret after closing and reopening the same organization', async () => {
    let resolve!: (value: unknown) => void
    mocks.create.mockImplementation(
      () =>
        new Promise((r) => {
          resolve = r
        }),
    )
    await render()
    await open()
    await submit()
    await act(async () => button('Close').click())
    await open()
    await act(async () => resolve({ value: 'closed-session-secret', permissions: [] }))
    expect(document.body.textContent).not.toContain('closed-session-secret')
  })
  it('blocks blind retries when the outcome is unknown', async () => {
    mocks.create.mockRejectedValueOnce(new Error('Network error'))
    await render()
    await open()
    await submit()
    await submit()
    expect(mocks.create).toHaveBeenCalledTimes(1)
    expect(document.body.textContent).toContain('check the key list')
  })
})

async function openAccessMenu() {
  await act(async () =>
    document
      .querySelector('[aria-label="Access preset"]')!
      .dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })),
  )
}

function accessOption(label: string) {
  return [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(
    (item) => item.textContent?.trim() === label || item.textContent?.trim().startsWith(`${label} · `),
  )
}

async function chooseAccess(label: string) {
  await openAccessMenu()
  const option = accessOption(label)
  expect(option).toBeTruthy()
  await act(async () => option!.click())
}
describe('API key selection completeness', () => {
  const supported = ordinary
  const summary = () => document.querySelector('[aria-live="polite"]')!.textContent
  async function toggle(label: string) {
    const field = [...document.querySelectorAll('label')].find((item) => item.textContent?.startsWith(label))!
    await act(async () => document.getElementById(field.htmlFor)!.click())
  }
  it('shows selected/available counts globally and in resource groups', async () => {
    await render()
    await open()
    expect(summary()).toContain('3/3 permissions selected')
    await act(async () => button('Adjust permissions').click())
    expect([...document.querySelectorAll('summary')].map((item) => item.textContent)).toEqual(
      expect.arrayContaining(['Boxes2/2 selected', 'Members1/1 selected']),
    )
  })
  it.each([supported, [P.WRITE_BOXES, P.READ_VOLUMES, P.WRITE_VOLUMES]])(
    'selects exactly the currently available set %#',
    async (...permissions) => {
      await render(permissions)
      await open()
      await chooseAccess('All available permissions')
      expect(summary()).toContain(`${permissions.length}/${permissions.length} permissions selected`)
      expect(summary()).toContain('All available permissions selected')
      await submit()
      expect(mocks.create.mock.calls[0][0].permissions.sort()).toEqual([...permissions].sort())
    },
  )
  it('deduplicates supported grants and excludes unsupported scopes', async () => {
    await render([P.WRITE_BOXES, P.WRITE_BOXES, 'read:boxes' as P])
    await open()
    await chooseAccess('All available permissions')
    expect(summary()).toContain('1/1 permissions selected')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES])
  })
  it('recognizes manual completeness and clears it when one permission is removed', async () => {
    await render([P.WRITE_BOXES, P.DELETE_BOXES])
    await open()
    await chooseAccess('Operate boxes')
    await chooseAccess('Custom access')
    await toggle('Delete boxes')
    expect(summary()).toContain('All available permissions selected')
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('Custom access')
    await toggle('Operate boxes')
    expect(summary()).toContain('1/2 permissions selected')
    expect(summary()).not.toContain('All available permissions selected')
    await toggle('Delete boxes')
    expect(summary()).toContain('0/2 permissions selected')
    await submit()
    expect(mocks.create).not.toHaveBeenCalled()
  })
  it('keeps an all-selection snapshot when new grants become available', async () => {
    await render([P.WRITE_BOXES])
    await open()
    await chooseAccess('All available permissions')
    await render([P.WRITE_BOXES, P.DELETE_BOXES])
    expect(summary()).toContain('1/2 permissions selected')
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('Custom access')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES])
  })
  it('excludes revoked selections from counts and blocks creation until removed', async () => {
    await render([P.WRITE_BOXES, P.DELETE_BOXES])
    await open()
    await chooseAccess('All available permissions')
    await render([P.WRITE_BOXES])
    expect(summary()).toContain('1/1 permissions selected')
    expect(summary()).not.toContain('All available permissions selected')
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('Custom access')
    expect(document.querySelector('summary')!.textContent).toBe('Boxes1/1 selected')
    await submit()
    expect(mocks.create).not.toHaveBeenCalled()
    await toggle('Delete boxes')
    expect(summary()).toContain('All available permissions selected')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES])
  })
  it.each(['loading', 'error'] as const)('hides stale completeness while permissions are %s', async (status) => {
    await render()
    await open()
    await chooseAccess('All available permissions')
    await act(async () =>
      root.render(
        <CreateApiKeyDialog organizationId="org-1" apiUrl="" availablePermissions={all} permissionsStatus={status} />,
      ),
    )
    expect(summary()).not.toContain('permissions selected')
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('Custom access')
    await submit()
    expect(mocks.create).not.toHaveBeenCalled()
  })
  it('does not describe an empty grantable set as all selected', async () => {
    await render([])
    await open()
    expect(summary()).toContain('0/0 permissions selected')
    expect(summary()).not.toContain('All available permissions selected')
    await act(async () =>
      document
        .querySelector('[aria-label="Access preset"]')!
        .dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })),
    )
    const option = [...document.querySelectorAll('[role="option"]')].find(
      (item) => item.textContent === 'All available permissions',
    )!
    expect(option.getAttribute('aria-disabled')).toBe('true')
  })
  it('replaces all with a narrower preset and resets on organization switch', async () => {
    await render(supported)
    await open()
    await chooseAccess('All available permissions')
    await chooseAccess('Operate boxes')
    expect(summary()).toContain('This preset includes 1 permission')
    await chooseAccess('All available permissions')
    await render(supported, 'org-2')
    expect(summary()).toContain('All available permissions selected')
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('All available permissions')
  })
})
describe('API key access presets', () => {
  it('explains the preset bundle without opening advanced settings', async () => {
    await render([...all, P.READ_VOLUMES, P.WRITE_VOLUMES])
    await open()
    await chooseAccess('Operate boxes')
    await chooseAccess('Manage box lifecycle')
    await chooseAccess('Use boxes with volumes')
    expect(document.body.textContent).toContain('This preset includes 3 permissions')
    const included = document.querySelector('[aria-label="Included permissions"]')!
    expect([...included.querySelectorAll('li')].map((item) => item.textContent)).toEqual([
      'Operate boxes',
      'View volumes',
      'Manage volumes',
    ])
    expect(button('Adjust permissions').getAttribute('aria-expanded')).toBe('false')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES, P.READ_VOLUMES, P.WRITE_VOLUMES])
  })
  it.each([
    ['Manage box lifecycle', [P.WRITE_BOXES, P.DELETE_BOXES]],
    ['Use boxes with volumes', [P.WRITE_BOXES, P.READ_VOLUMES, P.WRITE_VOLUMES]],
  ] as const)('submits the complete %s bundle without extra grants', async (label, permissions) => {
    await render([...all, P.READ_VOLUMES, P.WRITE_VOLUMES])
    await open()
    await chooseAccess(label)
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual(permissions)
  })
  it('disables a composite preset when any required permission is unavailable', async () => {
    await render([P.WRITE_BOXES, P.READ_VOLUMES])
    await open()
    await openAccessMenu()
    const option = [...document.querySelectorAll('[role="option"]')].find((item) =>
      item.textContent?.startsWith('Use boxes with volumes'),
    )!
    expect(option.getAttribute('aria-disabled')).toBe('true')
    expect(option.textContent).toContain('Manage volumes')
    await act(async () => document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })))
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES, P.READ_VOLUMES])
  })
  it('can return to all available permissions after choosing a narrower preset', async () => {
    await render()
    await open()
    await chooseAccess('Operate boxes')
    await chooseAccess('All available permissions')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual(all)
  })
  it('marks manual changes as custom and replaces the set when choosing a preset', async () => {
    await render()
    await open()
    await act(async () => button('Adjust permissions').click())
    const label = [...document.querySelectorAll('label')].find((item) => item.textContent?.startsWith('Delete boxes'))!
    await act(async () => document.getElementById(label.htmlFor)!.click())
    expect(document.querySelector('[aria-label="Access preset"]')!.textContent).toBe('Custom access')
    await chooseAccess('Operate boxes')
    await submit()
    expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES])
  })
})

it('preserves the completed secret during a membership refresh', async () => {
  await render()
  await open()
  await submit()
  await act(async () =>
    root.render(
      <CreateApiKeyDialog organizationId="org-1" apiUrl="" availablePermissions={all} permissionsStatus="loading" />,
    ),
  )
  expect(document.body.textContent).toContain('test-secret')
  await render()
  expect(document.body.textContent).toContain('test-secret')
})

it('allows an explicit permanent key with a custom access selection', async () => {
  await render([P.WRITE_BOXES])
  await open()
  await chooseAccess('Custom access')
  expect(document.body.textContent).toContain('Technical scopes')
  await act(async () =>
    document
      .querySelectorAll('[role="combobox"]')[1]
      .dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })),
  )
  const option = [...document.querySelectorAll<HTMLElement>('[role="option"]')].find(
    (item) => item.textContent === 'No expiration',
  )!
  await act(async () => option.click())
  await submit()
  expect(mocks.create.mock.calls[0][0].expiresAt).toBeNull()
  expect(mocks.create.mock.calls[0][0].permissions).toEqual([P.WRITE_BOXES])
})

it.each([
  [403, 'You can no longer grant these permissions'],
  [409, 'A key with this name already exists'],
  [503, 'Creation could not be confirmed'],
])('explains HTTP %s without discarding the name', async (status, message) => {
  mocks.create.mockRejectedValueOnce({ cause: { response: { status } } })
  await render()
  await open()
  await submit()
  expect(document.body.textContent).toContain(message)
  expect(document.querySelector<HTMLInputElement>('input[placeholder="Name"]')!.value).toBe('agent')
})

it('exposes a failed membership retry and keeps submission blocked', async () => {
  const retry = vi.fn().mockRejectedValue(new Error('offline'))
  await act(async () =>
    root.render(
      <CreateApiKeyDialog
        organizationId="org-1"
        apiUrl=""
        availablePermissions={[]}
        permissionsStatus="error"
        onRetryPermissions={retry}
      />,
    ),
  )
  await open()
  await act(async () => button('Refresh permissions').click())
  expect(retry).toHaveBeenCalledOnce()
  expect(document.body.textContent).toContain('Could not load permissions. Try again.')
  await submit()
  expect(mocks.create).not.toHaveBeenCalled()
})

it('disables creation when the loaded grantable set is empty', async () => {
  await render([])
  await open()
  expect(document.body.textContent).toContain('You have no permissions available to grant.')
  await submit()
  expect(mocks.create).not.toHaveBeenCalled()
})

it('discards an in-flight secret when permissions change and prevents blind retry', async () => {
  let resolve!: (value: unknown) => void
  mocks.create.mockImplementation(
    () =>
      new Promise((r) => {
        resolve = r
      }),
  )
  await render()
  await open()
  await submit()
  await render([P.WRITE_BOXES])
  await act(async () => resolve({ value: 'revoked-context-secret', permissions: [P.WRITE_BOXES] }))
  expect(document.body.textContent).not.toContain('revoked-context-secret')
  expect(document.body.textContent).toContain('Permissions changed during creation')
  await submit()
  expect(mocks.create).toHaveBeenCalledTimes(1)
})
