// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { AppDetail, AppStorage } from '@/lib/apps/types'
import { screen, within } from '@testing-library/dom'
import userEvent from '@testing-library/user-event'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { toast } from 'sonner'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { EnvironmentSwitcher } from './EnvironmentSwitcher'
import { CopyIconButton, PromptBlock } from './spec'
import { DatabaseTab } from './tabs/DatabaseTab'
import { VolumeFilesSheet } from './VolumeFiles'

vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
vi.mock('@/lib/apps/client', () => ({
  useAppsScope: () => ({ canWrite: true }),
  errorBody: () => undefined,
}))
vi.mock('@/hooks/mutations/useAppMutations', () => ({
  useAppMutation: () => ({}),
  useDeleteFile: () => ({}),
  useUploadFile: () => ({}),
}))
vi.mock('@/hooks/queries/useAppsQuery', () => ({
  useAppEnvironments: () => ({ data: [{ name: 'main', status: 'live' }] }),
  useAppDatabase: () => ({ data: { status: 'ready', tables: [{ name: 'sales', schema: 'public', rows: 20 }] } }),
  useTableRows: () => ({ data: { total: 20, columns: ['id'], rows: Array.from({ length: 20 }, (_, i) => [i]) } }),
  useVolumeListing: (_id: string, _volume: string, path: string) => ({
    data: {
      entries: path === '/' ? [{ type: 'dir', name: 'reports' }] : [{ type: 'file', name: 'totals.csv', size: 40 }],
    },
  }),
}))

const app = { id: 'shop', name: 'shop', environment: 'main', database: { injectedInto: [] } } as AppDetail
let root: Root
beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  vi.clearAllMocks()
  root = createRoot(document.body.appendChild(document.createElement('div')))
})
afterEach(() => {
  act(() => root.unmount())
  vi.unstubAllGlobals()
  document.body.innerHTML = ''
})

it('opens a folder with Enter, exposes named actions and returns to the parent by keyboard', async () => {
  const user = userEvent.setup()
  const volume = { name: 'photos', mountPath: '/data', sizeBytes: null } as AppStorage
  await act(async () => root.render(<VolumeFilesSheet app={app} volume={volume} onClose={vi.fn()} />))
  const folder = screen.queryByRole('button', { name: 'Open reports' })
  expect(folder?.tabIndex).toBe(0)
  await act(async () => {
    folder?.focus()
    await user.keyboard('{Enter}')
  })
  expect(screen.getByRole('button', { name: 'Download totals.csv' }).tabIndex).toBe(0)
  expect(screen.getByRole('button', { name: 'Delete totals.csv' }).tabIndex).toBe(0)
  await act(async () => {
    screen.getByRole('button', { name: 'Parent folder' }).focus()
    await user.keyboard('{Enter}')
  })
  expect(screen.getByRole('button', { name: /Open reports/ })).toBeTruthy()
})

it('makes the database row scroller keyboard reachable even for plain data cells', async () => {
  await act(async () =>
    root.render(<DatabaseTab app={app} section="tables" onSection={vi.fn()} onOpenDeployment={vi.fn()} />),
  )
  await act(async () => screen.getByRole('button', { name: 'Browse' }).click())
  const table = screen.getByRole('table')
  expect(within(table).getAllByRole('row')).toHaveLength(21)
  const scroller = table.parentElement
  if (!scroller) throw new Error('Missing row scroller')
  scroller.focus()
  expect(document.activeElement).toBe(scroller)
  expect(scroller.getAttribute('aria-label')).toContain('sales')
})

it('moves the selected environment source by arrow key and labels the group', async () => {
  const user = userEvent.setup()
  await act(async () =>
    root.render(
      <EnvironmentSwitcher appId="shop" appName="Shop" current="main" onSwitch={vi.fn()} onDelete={vi.fn()} />,
    ),
  )
  const trigger = screen.getByRole('button', { name: /Switch environment/ })
  await act(async () => trigger.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true, button: 0 })))
  await act(async () => screen.getByRole('menuitem', { name: 'New environment' }).click())
  const group = screen.getByRole('radiogroup')
  const [schema, data] = within(group).getAllByRole('radio')
  await act(async () => {
    schema.focus()
    await user.keyboard('{ArrowDown}')
  })
  expect(data.getAttribute('aria-checked')).toBe('true')
  expect(document.activeElement).toBe(data)
  expect(screen.getByRole('radiogroup', { name: 'Branch source' })).toBe(group)
})

it('never displays a copied prompt or check mark without clipboard support', async () => {
  vi.stubGlobal('navigator', { clipboard: undefined })
  await act(async () =>
    root.render(
      <>
        <PromptBlock text="Run the deployment" />
        <CopyIconButton title="Copy URL" text="https://example.test/" />
      </>,
    ),
  )
  for (const button of screen.getAllByRole('button')) await act(async () => button.click())
  expect(screen.queryByRole('button', { name: 'Copied' })).toBeNull()
  expect(screen.getByRole('button', { name: 'Copy URL' }).querySelector('.text-success')).toBeNull()
  expect(toast.error).toHaveBeenCalledTimes(2)
})

it('reports a denied database instruction copy and announces success only after a write', async () => {
  let reject!: (error: Error) => void
  const writeText = vi.fn().mockImplementationOnce(() => new Promise<void>((_, fail) => (reject = fail)))
  vi.stubGlobal('navigator', { clipboard: { writeText } })
  await act(async () =>
    root.render(<DatabaseTab app={app} section="connection" onSection={vi.fn()} onOpenDeployment={vi.fn()} />),
  )
  const button = screen.getByRole('button', { name: 'Copy instructions for your agent' })
  await act(async () => button.click())
  expect(writeText).toHaveBeenCalledWith(expect.stringContaining('boxlite app dev --app shop --env main'))
  expect(toast.success).not.toHaveBeenCalled()
  await act(async () => reject(new Error('Clipboard denied')))
  expect(toast.error).toHaveBeenCalledOnce()
  expect(toast.success).not.toHaveBeenCalled()
  writeText.mockResolvedValueOnce(undefined)
  await act(async () => button.click())
  expect(toast.success).toHaveBeenCalledOnce()
})
