// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import { Box, BoxDesiredState, BoxProgressPhase, BoxState, NetworkMode } from '@boxlite-ai/api-client'
import { BoxTable } from './index'
import { BoxBrowser } from './BoxBrowser'
import { type BoxTableProps } from './types'
import { toast } from 'sonner'

vi.mock('sonner', () => ({ toast: { error: vi.fn() } }))
vi.mock('@/hooks/useRegions', () => ({ useRegions: () => ({ getRegionName: () => 'US West' }) }))
vi.mock('@/hooks/useBoxMetrics', () => ({ useBoxMetrics: () => ({}) }))

const access = vi.hoisted(() => ({ canMutate: true }))

vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    authenticatedUserHasPermission: () => access.canMutate,
  }),
}))

vi.mock('@/components/ui/select', () => ({
  Select: ({
    value,
    onValueChange,
    disabled,
    children,
  }: {
    value: string
    onValueChange: (value: string) => void
    disabled?: boolean
    children: ReactNode
  }) => (
    <select
      aria-label="Rows per page"
      value={value}
      disabled={disabled}
      onChange={(event) => onValueChange(event.currentTarget.value)}
    >
      {children}
    </select>
  ),
  SelectContent: ({ children }: { children: ReactNode }) => <>{children}</>,
  SelectItem: ({ value, children }: { value: string; children: ReactNode }) => (
    <option value={value}>{children}</option>
  ),
  SelectTrigger: ({ children }: { children: ReactNode }) => <>{children}</>,
  SelectValue: () => null,
}))

function makeBox(id: string): Box {
  return {
    id,
    name: `box-${id}`,
    state: BoxState.STOPPED,
    cpu: 1,
    memory: 2,
    disk: 10,
    createdAt: '2026-06-01T00:00:00.000Z',
  } as Box
}

function getRequiredElement<T extends Element>(selector: string): T {
  const element = document.querySelector<T>(selector)

  if (!element) {
    throw new Error(`Missing expected element: ${selector}`)
  }

  return element
}

const baseProps: BoxTableProps = {
  data: Array.from({ length: 25 }, (_, index) => makeBox(`${index + 1}`)),
  boxIsLoading: {},
  boxStateIsTransitioning: {},
  handleStart: vi.fn(),
  handleStop: vi.fn(),
  handleDelete: vi.fn(),
  handleBulkDelete: vi.fn(),
  handleBulkStart: vi.fn(),
  handleBulkStop: vi.fn(),
  onRowClick: vi.fn(),
  pagination: {
    pageIndex: 1,
    pageSize: 25,
  },
  pageCount: 4,
  totalItems: 92,
  onPaginationChange: vi.fn(),
  sorting: {},
  onSortingChange: vi.fn(),
  filters: {},
  onFiltersChange: vi.fn(),
  handleRecover: vi.fn(),
}

describe('BoxTable pagination controls', () => {
  let root: Root | null = null

  beforeAll(() => {
    ;(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  })

  afterEach(() => {
    access.canMutate = true
    act(() => {
      root?.unmount()
    })
    root = null
    document.body.innerHTML = ''
    vi.clearAllMocks()
  })

  function renderBoxTable(overrides: Partial<BoxTableProps> & { isPageFetching?: boolean } = {}) {
    const host = document.createElement('div')
    document.body.appendChild(host)
    const props = {
      ...baseProps,
      ...overrides,
    }

    act(() => {
      root = createRoot(host)
      root.render(<BoxTable {...props} />)
    })

    return props
  }

  it.each([
    ['Start', BoxState.STOPPED, 'handleStart'],
    ['Recover', BoxState.ERROR, 'handleRecover'],
  ] as const)('dispatches %s for the selected box without opening its row', (label, state, handler) => {
    const box = { ...makeBox('action-target'), state, recoverable: true }
    const props = renderBoxTable({ data: [box] })
    const actions = document.querySelectorAll<HTMLButtonElement>(`button[title="${label}"]`)
    expect(actions).toHaveLength(2)

    actions.forEach((button) => act(() => button.click()))

    expect(props[handler]).toHaveBeenCalledTimes(2)
    expect(props[handler]).toHaveBeenCalledWith(box.id)
    expect(props.onRowClick).not.toHaveBeenCalled()
  })

  it('provides a native detail link without dispatching row navigation twice', () => {
    const onRowClick = vi.fn()
    renderBoxTable({ onRowClick, data: [makeBox('1')] })
    const link = document.querySelector<HTMLAnchorElement>('a[href="/dashboard/boxes/1"]')
    expect(link).not.toBeNull()
    act(() => link?.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true })))
    expect(onRowClick).toHaveBeenCalledTimes(1)
  })

  it.each(['metaKey', 'ctrlKey', 'shiftKey', 'altKey'])('preserves native detail navigation for %s', (modifier) => {
    const props = renderBoxTable({ data: [makeBox('native')] })
    const link = getRequiredElement<HTMLAnchorElement>('a[href="/dashboard/boxes/native"]')
    const event = new MouseEvent('click', { bubbles: true, cancelable: true, [modifier]: true })
    act(() => link.dispatchEvent(event))
    expect(event.defaultPrevented).toBe(false)
    expect(props.onRowClick).not.toHaveBeenCalled()
  })

  it('keeps detail links native when no row callback is provided', () => {
    renderBoxTable({ data: [makeBox('native')], onRowClick: undefined })
    const link = getRequiredElement<HTMLAnchorElement>('a[href="/dashboard/boxes/native"]')
    const event = new MouseEvent('click', { bubbles: true, cancelable: true })
    act(() => link.dispatchEvent(event))
    expect(event.defaultPrevented).toBe(false)
  })

  it('links only idle running Boxes to their own Terminal on both layouts', () => {
    const running = { ...makeBox('running'), state: BoxState.STARTED }
    renderBoxTable({
      data: [running, makeBox('stopped'), { ...running, id: 'busy' }],
      boxIsLoading: { busy: true },
    })
    const links = Array.from(document.querySelectorAll<HTMLAnchorElement>('a[title="Open terminal in a new tab"]'))
    expect(links.map((link) => link.getAttribute('href'))).toEqual(Array(2).fill('/dashboard/boxes/running/terminal'))
  })

  it('omits mutation controls for read-only members and preserves the Terminal link', () => {
    access.canMutate = false
    renderBoxTable({ data: [makeBox('stopped'), { ...makeBox('running'), state: BoxState.STARTED }] })
    expect(document.querySelector('button[title="Start"],button[title="More"]')).toBeNull()
    expect(document.querySelectorAll('a[title="Open terminal in a new tab"]')).toHaveLength(2)
  })

  it('keeps compact Box actions outside the navigation control', () => {
    renderBoxTable({ data: [makeBox('sample')] })
    const cards = getRequiredElement('[aria-label="Box cards"]')
    const copy = cards.querySelector('button[title="Copy name"]')!
    expect(copy.parentElement?.closest('button, a, [role="button"]')).toBeNull()
  })

  it.each(['Enter', ' '])('keeps %s on the copy button out of card navigation', (key) => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    const props = renderBoxTable({ data: [makeBox('keyboard')] })
    const card = getRequiredElement('[aria-label="Box cards"]')
    const copy = card.querySelector<HTMLButtonElement>('button[title="Copy name"]')!
    const event = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true })
    act(() => {
      copy.focus()
      copy.dispatchEvent(event)
    })
    expect(event.defaultPrevented).toBe(false)
    expect(props.onRowClick).not.toHaveBeenCalled()
    // jsdom does not synthesize a native button click from keyboard events.
    act(() => copy.click())
    expect(writeText).toHaveBeenCalledWith('box-keyboard')
    expect(props.onRowClick).not.toHaveBeenCalled()
    const open = getRequiredElement<HTMLButtonElement>('[aria-label="Box cards"] button[title="box-keyboard"]')
    act(() => open.click())
    expect(props.onRowClick).toHaveBeenCalledTimes(1)
  })

  it('keeps a transitioning box action disabled', () => {
    const props = renderBoxTable({ data: [{ ...makeBox('busy'), state: BoxState.STARTING }] })
    const actions = document.querySelectorAll<HTMLButtonElement>('button[title="Working…"]')
    expect(actions).toHaveLength(2)

    actions.forEach((button) => {
      expect(button.disabled).toBe(true)
      act(() => button.click())
    })

    expect(props.handleStart).not.toHaveBeenCalled()
    expect(props.handleStop).not.toHaveBeenCalled()
    expect(props.handleRecover).not.toHaveBeenCalled()
  })

  function focusBody() {
    // jsdom ignores blur() on disabled buttons. Simulate Chromium moving focus to the body.
    document.body.tabIndex = -1
    document.body.focus()
    document.body.removeAttribute('tabindex')
    expect(document.activeElement).toBe(document.body)
  }

  const running = ['a', 'b', 'c'].map((id) => ({
    ...makeBox(id),
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
  }))

  function renderInspector(overrides: Partial<BoxTableProps> = {}) {
    root ??= createRoot(document.body.appendChild(document.createElement('div')))
    act(() => {
      root?.render(
        <BoxBrowser
          {...baseProps}
          data={running}
          selectedId="a"
          view="list"
          listFallback={null}
          onSelectionChange={vi.fn()}
          {...overrides}
        />,
      )
    })
  }

  it('links visibly to the selected full page, including for a read-only viewer', () => {
    access.canMutate = false
    const data = [running[0], { ...running[1], id: 'team/a' }]
    for (const [selectedId, path] of [
      ['a', 'a'],
      ['team/a', 'team%2Fa'],
    ]) {
      renderInspector({ data, selectedId })
      const open = [...document.querySelectorAll('aside a')].find((a) => a.textContent === 'Open full page')
      expect(open?.getAttribute('href')).toBe(`/dashboard/boxes/${path}`)
      expect(document.querySelector('aside h2 a')?.getAttribute('href')).toBe(open?.getAttribute('href'))
    }
    renderInspector({ selectedId: 'none' })
    expect(document.querySelector('aside')).toBeNull()
  })

  it.each([
    [NetworkMode.ENABLED, [], ['bad.test'], 'Restricted outbound'],
    [NetworkMode.ENABLED, ['good.test'], ['bad.test'], 'Restricted outbound'],
    [NetworkMode.ENABLED, [], [], 'Enabled · No user rules'],
    [NetworkMode.DISABLED, [], ['bad.test'], 'Outbound disabled'],
    [undefined, [], [], 'Not available'],
  ] as const)('shows saved outbound policy %s %j %j in the inspector', (mode, allowed, denied, label) => {
    const network = mode && {
      outbound: { mode, allow_net: [...allowed], deny_net: [...denied] },
      inbound: { mode: NetworkMode.DISABLED, allow_net: [] },
    }
    renderInspector({ data: [{ ...running[0], network }] })
    expect(getRequiredElement('aside').textContent).toContain(label)
  })

  it('keeps the inspector toolbar focused on Box selection and closing', () => {
    renderInspector()
    const toolbar = getRequiredElement('aside .box-panel-bar')
    expect([...toolbar.querySelectorAll('button')].map((button) => button.getAttribute('aria-label'))).toEqual([
      'Previous Box',
      'Next Box',
      'Close details',
    ])
    expect(toolbar.textContent).toContain('1 of 3')
  })

  function interruptFocus(button: HTMLButtonElement, overrides: Partial<BoxTableProps> = { isPageLocked: true }) {
    button.focus()
    expect(document.activeElement).toBe(button)
    renderInspector(overrides)
    expect(button.disabled).toBe(true)
    focusBody()
  }

  it.each(['Next Box', 'Terminal', 'Stop'])(
    'returns inspector focus to %s only for the same Box and control',
    (name) => {
      renderInspector()
      const button = [...document.querySelectorAll<HTMLButtonElement>('aside button')].find(
        (item) => (item.getAttribute('aria-label') ?? item.textContent) === name,
      )
      if (!button) throw new Error(`Missing inspector button: ${name}`)
      interruptFocus(button)
      renderInspector()
      expect(document.activeElement).toBe(button)

      interruptFocus(button)
      const search = document.body.appendChild(document.createElement('input'))
      search.focus()
      search.blur()
      renderInspector()
      expect(document.activeElement).toBe(document.body)

      interruptFocus(button)
      renderInspector({ isPageLocked: true, selectedId: 'b' })
      renderInspector({ selectedId: 'b' })
      expect(document.querySelector('aside h2')?.textContent).toBe('box-b')
      expect(button.isConnected && !button.disabled).toBe(true)
      expect(document.activeElement).toBe(document.body)
    },
  )

  it('discards inspector focus when reordering leaves Next Box disabled', () => {
    renderInspector()
    const next = getRequiredElement<HTMLButtonElement>('aside [aria-label="Next Box"]')
    interruptFocus(next)
    const focus = vi.spyOn(next, 'focus')
    renderInspector({ data: [...running].reverse() })
    expect(next.disabled).toBe(true)
    expect(focus).not.toHaveBeenCalled()
    focus.mockRestore()
    expect(document.activeElement).toBe(document.body)
    renderInspector()
    expect(next.disabled).toBe(false)
    interruptFocus(next)
    renderInspector()
    expect(document.activeElement).toBe(next)
  })

  it('restores inspector focus after polling but never after a Box operation alone', () => {
    renderInspector()
    const stop = getRequiredElement<HTMLButtonElement>('aside .box-panel-actions button:last-child')
    expect(stop.textContent).toBe('Stop')
    for (const key of ['boxIsLoading', 'boxStateIsTransitioning'] as const) {
      interruptFocus(stop, { [key]: { a: true } })
      const focus = vi.spyOn(stop, 'focus')
      renderInspector()
      expect(focus).not.toHaveBeenCalled()
      expect(document.activeElement).toBe(document.body)
      focus.mockRestore()
    }
    interruptFocus(stop)
    renderInspector()
    expect(document.activeElement).toBe(stop)
    interruptFocus(stop)
    renderInspector({ data: [makeBox('a')] })
    expect(stop.isConnected).toBe(false)
    expect(document.activeElement).toBe(document.body)
  })

  it('returns focus after a poll unless the user focused another control', () => {
    const props = renderBoxTable({ data: [makeBox('polling')], view: 'list' })
    const trigger = getRequiredElement<HTMLButtonElement>('table [aria-label^="Actions for "]')
    const search = document.body.appendChild(document.createElement('input'))
    trigger.focus()
    act(() => root?.render(<BoxTable {...props} isPageLocked />))
    focusBody()
    act(() => root?.render(<BoxTable {...props} />))
    expect(document.activeElement).toBe(trigger)
    act(() => root?.render(<BoxTable {...props} isPageLocked />))
    search.focus()
    act(() => root?.render(<BoxTable {...props} />))
    expect(document.activeElement).toBe(search)
  })

  it('cancels focus restoration if the user visits search and leaves it during a poll', () => {
    const props = renderBoxTable({ data: [makeBox('polling')], view: 'list' })
    const trigger = getRequiredElement<HTMLButtonElement>('table [aria-label^="Actions for "]')
    const search = document.body.appendChild(document.createElement('input'))
    trigger.focus()
    act(() => root?.render(<BoxTable {...props} isPageLocked />))
    search.focus()
    expect(document.activeElement).toBe(search)
    search.blur()
    expect(document.activeElement).toBe(document.body)
    act(() => root?.render(<BoxTable {...props} />))
    expect(document.activeElement).toBe(document.body)
  })

  it('keeps an open actions menu mounted and blocks stale actions until refresh finishes', async () => {
    const box = { ...makeBox('polling'), state: BoxState.STARTED, desiredState: BoxDesiredState.STARTED }
    const props = renderBoxTable({ data: [box], view: 'list' })
    const trigger = getRequiredElement<HTMLButtonElement>('table [aria-label^="Actions for "]')
    await act(async () => {
      trigger.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 }))
    })
    const stop = getRequiredElement<HTMLElement>('[role="menuitem"]')
    expect(stop.textContent?.trim()).toBe('Stop')
    await act(async () => root?.render(<BoxTable {...props} isPageLocked />))
    expect(trigger.isConnected).toBe(true)
    expect(stop.isConnected).toBe(true)
    expect(stop.getAttribute('aria-disabled')).toBe('true')
    act(() => stop.click())
    expect(props.handleStop).not.toHaveBeenCalled()
    await act(async () => root?.render(<BoxTable {...props} />))
    expect(stop.isConnected).toBe(true)
    await act(async () => stop.click())
    expect(props.handleStop).toHaveBeenCalledWith(box.id)
  })

  it.each(['tr', '.box-card'])('stops from the selected %s menu without opening details', async (selector) => {
    const box = { ...makeBox('target'), state: BoxState.STARTED }
    const props = renderBoxTable({ data: [box] })
    expect(document.querySelector('button[title="Stop"]')).toBeNull()
    await act(async () => {
      getRequiredElement(selector + ' [aria-label="Actions for box-target"]').dispatchEvent(
        new MouseEvent('pointerdown', { bubbles: true, button: 0 }),
      )
    })
    const stop = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].find(
      (item) => item.textContent?.trim() === 'Stop',
    )
    if (!stop) throw new Error('Stop is missing from the Box menu')
    await act(async () => stop.click())
    expect(props.handleStop).toHaveBeenCalledWith(box.id)
    expect(props.onRowClick).not.toHaveBeenCalled()
  })

  it('opens checkpoint capture for the selected Box from More without opening its row', async () => {
    const box = { ...makeBox('capture-source'), desiredState: BoxDesiredState.STOPPED }
    const onCreateCheckpoint = vi.fn()
    const props = renderBoxTable({ data: [box], onCreateCheckpoint })
    await act(async () => {
      getRequiredElement('[aria-label^="Actions for "]').dispatchEvent(
        new MouseEvent('pointerdown', { bubbles: true, button: 0 }),
      )
    })
    const action = Array.from(document.querySelectorAll<HTMLElement>('[role="menuitem"]')).find(
      (item) => item.textContent?.trim() === 'Checkpoint',
    )
    expect(action).toBeDefined()
    await act(async () => action!.click())
    expect(onCreateCheckpoint).toHaveBeenCalledWith(box)
    expect(props.onRowClick).not.toHaveBeenCalled()
  })

  it('does not offer checkpoint capture for a source changing state', async () => {
    const box = { ...makeBox('busy-source'), desiredState: BoxDesiredState.STARTED }
    renderBoxTable({ data: [box], onCreateCheckpoint: vi.fn() })
    await act(async () => {
      getRequiredElement('[aria-label^="Actions for "]').dispatchEvent(
        new MouseEvent('pointerdown', { bubbles: true, button: 0 }),
      )
    })
    expect(
      Array.from(document.querySelectorAll('[role="menuitem"]')).some(
        (item) => item.textContent?.trim() === 'Checkpoint',
      ),
    ).toBe(false)
  })

  it('does not navigate when the click ends a text selection over a row', () => {
    const onRowClick = vi.fn()
    renderBoxTable({ onRowClick, data: [makeBox('1')] })

    // Desktop row and mobile card both carry the row-navigation click handler.
    const clickTargets = Array.from(document.querySelectorAll<HTMLElement>('div.cursor-pointer, tr.cursor-pointer'))
    expect(clickTargets).toHaveLength(2)

    const nameEl = document.querySelector('[aria-label="Box cards"] button[title="box-1"]')
    if (!nameEl) throw new Error('Missing box name element')

    // Simulate the tail end of a drag-to-copy: text is selected when the
    // mouseup fires the row's click.
    const selection = window.getSelection()
    if (!selection) throw new Error('Missing selection API')
    const range = document.createRange()
    range.selectNodeContents(nameEl)
    selection.removeAllRanges()
    selection.addRange(range)
    expect(selection.isCollapsed).toBe(false)

    for (const target of clickTargets) {
      act(() => {
        target.click()
      })
    }
    expect(onRowClick).not.toHaveBeenCalled()

    // A plain click (no selection) still navigates.
    selection.removeAllRanges()
    act(() => {
      clickTargets[0].click()
    })
    expect(onRowClick).toHaveBeenCalledWith(expect.objectContaining({ id: '1' }))
  })

  it('copies the box name without navigating when the copy button is clicked', () => {
    const writeText = vi.fn()
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })

    const onRowClick = vi.fn()
    renderBoxTable({ onRowClick, data: [makeBox('1')] })

    const copyButtons = Array.from(document.querySelectorAll<HTMLButtonElement>('button[title="Copy name"]'))
    // Desktop row and mobile card each render one.
    expect(copyButtons.length).toBe(2)

    act(() => {
      copyButtons[0].click()
    })

    expect(writeText).toHaveBeenCalledWith('box-1')
    expect(onRowClick).not.toHaveBeenCalled()
  })

  it.each(['rejected', 'unavailable'])('reports a %s clipboard without claiming a copied name', async (failure) => {
    const rejection = Promise.reject(new Error('Clipboard denied'))
    void rejection.catch(() => {})
    const writeText = vi.fn().mockReturnValue(rejection)
    Object.defineProperty(navigator, 'clipboard', {
      value: failure === 'unavailable' ? undefined : { writeText },
      configurable: true,
    })
    const props = renderBoxTable({ data: [makeBox('clipboard')] })
    const button = getRequiredElement<HTMLButtonElement>('button[title="Copy name"]')

    await act(async () => button.click())

    expect(toast.error).toHaveBeenCalledWith(
      failure === 'unavailable' ? 'Clipboard not supported' : 'Failed to copy to clipboard',
    )
    expect(button.querySelector('.lucide-check')).toBeNull()
    expect(props.onRowClick).not.toHaveBeenCalled()
  })

  it('waits for the clipboard before showing copy success', async () => {
    let completeCopy = () => {}
    const writeText = vi.fn().mockReturnValue(new Promise<void>((resolve) => (completeCopy = resolve)))
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    renderBoxTable({ data: [makeBox('clipboard')] })
    const button = getRequiredElement<HTMLButtonElement>('button[title="Copy name"]')

    await act(async () => button.click())
    expect(button.querySelector('.lucide-check')).toBeNull()

    await act(async () => completeCopy())
    expect(button.querySelector('.lucide-check')).not.toBeNull()
  })

  it.each([25, 50])('keeps single-page size controls only to reset a custom size of %i', (pageSize) => {
    renderBoxTable({ pageCount: 1, pagination: { pageIndex: 0, pageSize } })
    expect(!!document.querySelector('select[aria-label="Rows per page"]')).toBe(pageSize !== 25)
  })

  it('lets the user choose how many boxes are shown per page', () => {
    const onPaginationChange = vi.fn()
    renderBoxTable({ onPaginationChange })

    const pageSizeSelect = getRequiredElement<HTMLSelectElement>('select[aria-label="Rows per page"]')

    expect(pageSizeSelect.value).toBe('25')

    act(() => {
      pageSizeSelect.value = '50'
      pageSizeSelect.dispatchEvent(new Event('change', { bubbles: true }))
    })

    expect(onPaginationChange).toHaveBeenCalledWith({ pageIndex: 0, pageSize: 50 })
  })

  it('prevents stacked page requests while a page change is loading', () => {
    const onPaginationChange = vi.fn()
    renderBoxTable({
      isPageFetching: true,
      onPaginationChange,
    })

    expect(document.body.textContent).toContain('Loading boxes...')
    expect(document.body.textContent).not.toContain('Showing 26-50 of 92 boxes')
    expect(document.body.textContent).toContain('Loading page')

    const nextButton = getRequiredElement<HTMLButtonElement>('button[title="Next"]')
    expect(nextButton.disabled).toBe(true)

    act(() => {
      nextButton.click()
    })

    expect(onPaginationChange).not.toHaveBeenCalled()
  })

  it('allows pagination controls when the current page is not being replaced', () => {
    const onPaginationChange = vi.fn()
    renderBoxTable({ onPaginationChange })

    const nextButton = getRequiredElement<HTMLButtonElement>('button[title="Next"]')
    expect(nextButton.disabled).toBe(false)

    act(() => {
      nextButton.click()
    })

    expect(onPaginationChange).toHaveBeenCalledWith({ pageIndex: 2, pageSize: 25 })
  })
})

describe('BoxTable first pull', () => {
  let root: Root | null = null

  beforeAll(() => {
    ;(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  })

  afterEach(() => {
    act(() => root?.unmount())
    root = null
    document.body.innerHTML = ''
  })

  function renderRow(box: Box) {
    const host = document.createElement('div')
    document.body.appendChild(host)
    act(() => {
      root = createRoot(host)
      root.render(<BoxTable {...baseProps} data={[box]} />)
    })
  }

  // A first pull is the one slow step the API reports; a box that sits in
  // creating for a minute should say why rather than look stuck.
  it('says a box is pulling its image while the API reports a first pull', () => {
    renderRow({
      ...makeBox('1'),
      state: BoxState.CREATING,
      progress: { phase: BoxProgressPhase.PREPARING_IMAGE, retryAfterMs: 5000 },
    })

    expect(document.body.textContent).toContain('Pulling image')
  })

  it('says a creating box is starting when no pull is reported', () => {
    renderRow({ ...makeBox('1'), state: BoxState.CREATING })

    expect(document.body.textContent).toContain('Starting')
    expect(document.body.textContent).not.toContain('Pulling image')
  })
})

describe('BoxTable empty state', () => {
  let root: Root | null = null

  beforeAll(() => {
    ;(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
  })

  afterEach(() => {
    act(() => {
      root?.unmount()
    })
    root = null
    document.body.innerHTML = ''
    vi.clearAllMocks()
  })

  function renderEmpty(overrides: Partial<BoxTableProps> = {}) {
    const host = document.createElement('div')
    document.body.appendChild(host)
    const props: BoxTableProps = { ...baseProps, data: [], totalItems: 0, pageCount: 0, ...overrides }

    act(() => {
      root = createRoot(host)
      root.render(<BoxTable {...props} />)
    })

    return props
  }

  function quickstartButtons() {
    return Array.from(document.querySelectorAll('button')).filter((button) =>
      button.textContent?.startsWith('Open Quickstart'),
    )
  }

  it('offers filter recovery in the compact empty list', () => {
    const onFiltersChange = vi.fn()
    renderEmpty({ filters: { idOrName: 'missing' }, onFiltersChange })
    const mobile = document.querySelector('[role="region"][aria-label="Box cards"]')!
    expect(mobile.textContent).toContain('No matching Boxes')
    const clear = [...mobile.querySelectorAll('button')].find((button) => button.textContent === 'Clear filter')!
    act(() => clear.click())
    expect(onFiltersChange).toHaveBeenCalledWith({ idOrName: undefined })
    expect(mobile.textContent).not.toContain('Open Quickstart')
  })

  it('distinguishes an empty search and offers to clear its filter', () => {
    const onFiltersChange = vi.fn()
    renderEmpty({ filters: { idOrName: 'missing' }, onFiltersChange })
    expect(document.body.textContent).toContain('No matching Boxes')
    expect(quickstartButtons()).toHaveLength(0)
    const clear = [...document.querySelectorAll('button')].find((button) => button.textContent === 'Clear filter')!
    act(() => clear.click())
    expect(onFiltersChange).toHaveBeenCalledWith({ idOrName: undefined })
  })

  it('shows no empty-state copy without a filter, because empty organizations get Quickstart', () => {
    renderEmpty()

    expect(quickstartButtons()).toHaveLength(0)
    expect(document.body.textContent).not.toContain('No Boxes yet')
  })
})
