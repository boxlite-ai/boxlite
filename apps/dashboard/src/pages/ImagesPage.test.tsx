// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import React, { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import Images from './ImagesPage'

vi.mock('@/components/images/ImageCatalog', () => ({ ImageCatalog: () => <div>CATALOG-PANEL</div> }))
vi.mock('@/components/images/RegistriesPanel', () => ({ RegistriesPanel: () => <div>REGISTRIES-PANEL</div> }))

let root: Root | null = null

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
})

afterEach(() => {
  act(() => root?.unmount())
  root = null
  document.body.innerHTML = ''
})

async function renderPage(tab: 'images' | 'registries', entry = '/dashboard/images') {
  const host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
  await act(async () =>
    root?.render(
      <MemoryRouter initialEntries={[entry]}>
        <Images tab={tab} />
      </MemoryRouter>,
    ),
  )
}

const tab = (name: string) =>
  [...document.querySelectorAll('nav[aria-label="Image views"] a')].find((link) => link.textContent === name)

// Images and the private registries their boxes pull from are one page: the
// reader who needs a private image is already on it.
describe('the images page', () => {
  it('shows the image list on its first tab', async () => {
    await renderPage('images')

    expect(tab('Images')?.getAttribute('aria-current')).toBe('page')
    expect(tab('Private registries')?.hasAttribute('aria-current')).toBe(false)
    expect(document.body.textContent).toContain('CATALOG-PANEL')
    expect(document.body.textContent).not.toContain('REGISTRIES-PANEL')
  })

  it('shows private registries on its second tab', async () => {
    await renderPage('registries', '/dashboard/images/registries')

    expect(tab('Private registries')?.getAttribute('aria-current')).toBe('page')
    expect(tab('Images')?.hasAttribute('aria-current')).toBe(false)
    expect(document.body.textContent).toContain('REGISTRIES-PANEL')
  })

  it.each(['images', 'registries'] as const)('keeps the Images heading above the %s tab', async (view) => {
    await renderPage(view)
    expect(document.querySelector('h1')?.textContent).toBe('Images')
  })

  // Each tab is a route, so a box's pull error can link straight to the
  // second one; the query it carries names the registry to connect.
  it.each(['images', 'registries'] as const)('links both tabs from the %s tab, keeping the query', async (view) => {
    await renderPage(view, '/dashboard/images?connect=ghcr.io')

    expect(tab('Images')?.getAttribute('href')).toBe('/dashboard/images')
    expect(tab('Private registries')?.getAttribute('href')).toBe('/dashboard/images/registries?connect=ghcr.io')
  })
  it('preserves the registry query when following the image guide', async () => {
    await renderPage('images', '/dashboard/images?connect=ghcr.io')
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-controls="image-add-guide"]')?.click())
    expect(document.querySelector('#image-add-guide')?.hasAttribute('hidden')).toBe(false)
    expect(document.querySelector('#image-add-guide a')?.getAttribute('href')).toBe(
      '/dashboard/images/registries?connect=ghcr.io',
    )
  })
  it('links image-creation help directly to the Cloud image task guide', async () => {
    await renderPage('images')
    await act(async () => document.querySelector<HTMLButtonElement>('[aria-controls="image-add-guide"]')?.click())
    const link = document.querySelector<HTMLAnchorElement>('#image-add-guide a[target="_blank"]')
    expect(link?.href).toBe('https://docs.boxlite.ai/cloud/use-your-image')
    expect(link?.textContent).toBe('Use your own image ↗')
  })
})
