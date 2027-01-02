// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteError } from '@/api/errors'
import { OrganizationRolePermissionsEnum } from '@boxlite-ai/api-client'
import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { MemoryRouter } from 'react-router-dom'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import ImageDetails from './ImageDetails'

function typeInto(el: HTMLInputElement, value: string) {
  const desc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')
  desc?.set?.call(el, value)
  el.dispatchEvent(new Event('input', { bubbles: true }))
}

const state = vi.hoisted(() => ({
  image: undefined as unknown,
  isLoading: false,
  error: null as Error | null,
  references: {} as { isPending?: boolean; isError?: boolean; truncated?: boolean },
  byImage: new Map<string, unknown[]>(),
  deniedPermissions: [] as string[],
  codeRef: null as string | null,
}))

const mocks = vi.hoisted(() => ({
  pin: vi.fn(),
  unpin: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
  retryImage: vi.fn(),
  retryBoxes: vi.fn(),
}))

vi.mock('@/hooks/queries/useImagesQuery', () => ({
  useImageQuery: () => ({
    data: state.image,
    isLoading: state.isLoading,
    error: state.error,
    refetch: mocks.retryImage,
  }),
}))
vi.mock('@/hooks/queries/useBoxesByImageQuery', () => ({
  useBoxesByImageQuery: () => ({
    byImage: state.byImage,
    byId: { size: 200 },
    ...state.references,
    refetch: mocks.retryBoxes,
  }),
}))
vi.mock('@/hooks/mutations/useImageAliasMutations', () => ({
  usePinImageTagMutation: () => ({ mutateAsync: mocks.pin, isPending: false }),
  useUnpinImageTagMutation: () => ({ mutateAsync: mocks.unpin, isPending: false }),
}))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({
    selectedOrganization: { id: 'org-1' },
    organizationMembers: [{ userId: 'auth0|chen', name: 'Chen Ming', email: 'chen@example.com' }],
    authenticatedUserHasPermission: (permission: string) => !state.deniedPermissions.includes(permission),
  }),
}))
vi.mock('@/components/images/UseImageSheet', () => ({
  UseImageSheet: ({ imageRef }: { imageRef: string | null }) => {
    state.codeRef = imageRef
    return null
  },
}))
vi.mock('react-router-dom', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react-router-dom')>()),
  useParams: () => ({ idOrRef: 'img-1' }),
}))
vi.mock('sonner', () => ({ toast: { error: mocks.toastError, success: mocks.toastSuccess } }))

const DIGEST_NEW = 'sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
const DIGEST_OLD = 'sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'

const ORG_IMAGE = {
  id: 'img-1',
  name: 'quay.io/acme/app',
  curated: false,
  curatedRef: null,
  aliases: ['latest', 'v1'],
  versionCount: 2,
  sizeBytes: 4096,
  lastUsedAt: null,
  createdAt: '2026-01-01T00:00:00.000Z',
  history: [
    {
      aliasName: 'latest',
      fromVersionId: null,
      fromDigest: null,
      toVersionId: 'ver-2',
      toDigest: DIGEST_NEW,
      actorId: 'auth0|chen',
      createdAt: '2026-01-02T00:00:00.000Z',
    },
    {
      aliasName: 'v1',
      fromVersionId: null,
      fromDigest: null,
      toVersionId: 'ver-1',
      toDigest: DIGEST_OLD,
      actorId: null,
      createdAt: '2026-01-01T00:00:00.000Z',
    },
  ],
  versions: [
    {
      id: 'ver-2',
      digest: DIGEST_NEW,
      sizeBytes: 2048,
      aliases: ['latest'],
      lastUsedAt: null,
      upstreamMissingAt: null,
      sourceRef: 'quay.io/acme/app:latest',
      createdAt: '2026-01-02T00:00:00.000Z',
    },
    {
      id: 'ver-1',
      digest: DIGEST_OLD,
      sizeBytes: 2048,
      aliases: ['v1'],
      lastUsedAt: '2026-01-01T00:00:00.000Z',
      upstreamMissingAt: '2026-01-03T00:00:00.000Z',
      sourceRef: 'quay.io/acme/app:v1',
      createdAt: '2026-01-01T00:00:00.000Z',
    },
  ],
}

const BUILT_IN_IMAGE = {
  ...ORG_IMAGE,
  id: null,
  name: 'python',
  curated: true,
  curatedRef: 'docker.io/library/python:3.12-slim',
  aliases: [],
  versionCount: 0,
  sizeBytes: null,
  versions: [],
  history: [],
}

let root: Root | null = null

beforeEach(() => {
  globalThis.IS_REACT_ACT_ENVIRONMENT = true
  state.image = ORG_IMAGE
  state.isLoading = false
  state.error = null
  state.references = {}
  state.byImage = new Map()
  state.deniedPermissions = []
  state.codeRef = null
  vi.resetAllMocks()
  mocks.pin.mockResolvedValue(undefined)
  mocks.unpin.mockResolvedValue(undefined)
})

afterEach(() => {
  act(() => root?.unmount())
  root = null
  document.body.innerHTML = ''
})

async function renderPage() {
  const host = document.createElement('div')
  document.body.appendChild(host)
  root = createRoot(host)
  await act(async () =>
    root?.render(
      <MemoryRouter>
        <ImageDetails />
      </MemoryRouter>,
    ),
  )
}

const text = () => document.body.textContent ?? ''
const button = (label: string) => [...document.querySelectorAll('button')].find((b) => b.textContent === label)
const buttons = (label: string) => [...document.querySelectorAll('button')].filter((b) => b.textContent === label)

describe('an organization image', () => {
  it('links back to the image list', async () => {
    await renderPage()
    const back = [...document.querySelectorAll('a')].find((link) => link.textContent === 'Images')
    expect(back?.getAttribute('href')).toBe('/dashboard/images')
  })

  it('lists its tags with the digest each is pinned to, and every version', async () => {
    await renderPage()

    expect(text()).toContain('quay.io/acme/app')
    expect(text()).toContain('2 pinned')
    const version = (digest: string) => document.querySelector<HTMLButtonElement>(`button[title="${digest}"]`)
    for (const digest of [DIGEST_NEW, DIGEST_OLD]) {
      const trigger = version(digest)
      expect(trigger?.textContent).toBe(`${digest.slice(0, 19)}…`)
      expect(trigger?.getAttribute('aria-label')).toBe(`View version ${trigger?.textContent}`)
    }
    await act(async () => version(DIGEST_OLD)?.click())
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain('quay.io/acme/app:v1')
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain(DIGEST_OLD)
  })

  // Recorded once and never cleared, so it is a past event, not a live state;
  // only runners with a cached copy can keep starting this version.
  it('marks a version a pull found gone upstream, in the past tense', async () => {
    await renderPage()

    expect(text()).toContain('Gone upstream')
    const mark = [...document.querySelectorAll('span[tabindex="0"]')].find((s) => s.textContent === 'Gone upstream')
    expect(mark?.getAttribute('title')).toContain('Runners that cached this version can still start it')
    expect(mark?.getAttribute('title')).toContain('pin an available version under a new alias')
  })

  it('names who pinned each tag: a member by name, or the first pull', async () => {
    await renderPage()

    expect(text()).toContain('Chen Ming')
    expect(text()).not.toContain('auth0|chen')
    expect(text()).toContain('first pull')
    expect(text()).toContain('unpins are not recorded')
  })

  it('says when no version has been recorded yet', async () => {
    state.image = { ...ORG_IMAGE, versions: [], versionCount: 0, aliases: [], history: [] }
    await renderPage()

    expect(text()).toContain('No versions recorded yet.')
    expect(text()).toContain('No tag is pinned.')
  })

  // Every box not destroyed blocks removal, stopped ones included, so they
  // are listed where the reader can open them.
  it.each([false, true])('lists referencing Boxes and labels the count (truncated: %s)', async (truncated) => {
    state.references = { truncated }
    state.byImage = new Map([
      [
        'quay.io/acme/app',
        [
          { id: 'b1', name: 'agile-otter', state: 'started', createdAt: '2026-01-01T00:00:00.000Z' },
          { id: 'b2', name: 'quiet-heron', state: 'stopped', createdAt: '2026-01-01T00:00:00.000Z' },
        ],
      ],
    ])
    await renderPage()

    const heading = [...document.querySelectorAll('h2')].find((h) => h.textContent === 'Boxes referencing this image')
    expect(heading?.nextElementSibling?.textContent).toBe(truncated ? '2+' : '2')
    const links = [...document.querySelectorAll('a')].map((a) => [a.textContent, a.getAttribute('href')])
    expect(links).toContainEqual(['agile-otter', '/dashboard/boxes/b1'])
    expect(links).toContainEqual(['quiet-heron', '/dashboard/boxes/b2'])
    expect(text()).not.toContain('all must be destroyed before removal')
  })

  it('does not infer removal eligibility from a complete empty Box list', async () => {
    await renderPage()

    expect(text()).toContain('No Boxes reference this image')
    expect(text()).not.toContain('can be removed')
  })

  it.each([
    [{ isPending: true }, 'Checking Box references'],
    [{ truncated: true }, 'Only the first 200 Boxes'],
    [{ isError: true }, 'Could not load Box references'],
  ] as const)('distinguishes incomplete Box lookups %j from an empty result', async (references, message) => {
    state.references = references
    await renderPage()
    expect(text()).toContain(message)
    expect(text()).not.toContain('can be removed')
    expect(text()).not.toContain('No Boxes reference')
    if (state.references.isError) {
      await act(async () => button('Retry')?.click())
      expect(mocks.retryBoxes).toHaveBeenCalledOnce()
      expect(mocks.retryImage).not.toHaveBeenCalled()
    }
  })

  it('labels cached Box references when the refresh fails', async () => {
    state.byImage.set(ORG_IMAGE.name, [{ id: 'b1', name: 'agile-otter', state: 'started', createdAt: '2026-01-01' }])
    state.references = { isError: true }
    await renderPage()
    expect(text()).toContain('agile-otter')
    expect(text()).toContain('Could not refresh Box references')
  })
})

describe('image usage guidance', () => {
  it('offers SDK guidance without duplicate Box creation controls', async () => {
    await renderPage()
    expect(button('Create Box')).toBeUndefined()
    expect(button('New Box')).toBeUndefined()
    expect(button('Use version')).toBeUndefined()
    await act(async () => button('View SDK example')?.click())
    expect(state.codeRef).toBe('quay.io/acme/app:latest')
  })

  it('keeps SDK guidance available without box creation permission', async () => {
    state.deniedPermissions = [OrganizationRolePermissionsEnum.WRITE_BOXES]
    await renderPage()
    await act(async () => button('View SDK example')?.click())
    expect(state.codeRef).toBe('quay.io/acme/app:latest')
    expect(button('Create Box')).toBeUndefined()
  })
})

describe('pinning and unpinning tags', () => {
  it('pins a tag to the version chosen', async () => {
    await renderPage()
    expect(button('Pin a tag')?.getAttribute('data-console-action')).toBe('new_image_tag')
    await act(async () => button('Pin a tag')?.click())

    await act(async () => typeInto(document.getElementById('pin-tag') as HTMLInputElement, 'stable'))
    await act(async () => (document.getElementById('pin-tag') as HTMLInputElement).form?.requestSubmit())

    expect(mocks.pin).toHaveBeenCalledWith({
      idOrRef: 'img-1',
      alias: 'stable',
      versionId: 'ver-2',
      organizationId: 'org-1',
    })
  })

  // The API refuses an existing name even for the same version; the form says
  // so before sending, and what to do instead.
  it('refuses a tag that is already pinned before sending it', async () => {
    await renderPage()
    await act(async () => button('Pin a tag')?.click())

    await act(async () => typeInto(document.getElementById('pin-tag') as HTMLInputElement, 'v1'))

    expect(text()).toContain('v1 is already pinned. Unpin it first.')
    expect(button('Pin')?.disabled).toBe(true)
  })

  it('refuses a name that is not OCI tag syntax before sending it', async () => {
    await renderPage()
    await act(async () => button('Pin a tag')?.click())

    await act(async () => typeInto(document.getElementById('pin-tag') as HTMLInputElement, '-bad'))

    expect(text()).toContain('Letters, digits')
    expect(button('Pin')?.disabled).toBe(true)
  })

  it('reports the API’s reason when a pin is refused', async () => {
    mocks.pin.mockRejectedValue(new BoxliteError('version is not ready'))
    await renderPage()
    await act(async () => button('Pin a tag')?.click())
    await act(async () => typeInto(document.getElementById('pin-tag') as HTMLInputElement, 'stable'))
    await act(async () => (document.getElementById('pin-tag') as HTMLInputElement).form?.requestSubmit())

    expect(mocks.toastError).toHaveBeenCalledWith(
      'Could not pin stable',
      expect.objectContaining({ description: 'version is not ready' }),
    )
  })

  it('unpins the tag its row names', async () => {
    await renderPage()

    await act(async () => buttons('Unpin')[1]?.click())

    expect(mocks.unpin).toHaveBeenCalledWith({ idOrRef: 'img-1', alias: 'v1', organizationId: 'org-1' })
  })

  it('offers no pin or unpin to a member who may not change images', async () => {
    state.deniedPermissions = [OrganizationRolePermissionsEnum.WRITE_IMAGES]
    await renderPage()

    expect(button('Pin a tag')).toBeUndefined()
    expect(buttons('Unpin')).toHaveLength(0)
  })
})

describe('a built-in image', () => {
  // Operator configuration: nothing of this organization's to pin, count or remove.
  it('is presented as built-in, with its tag managed and nothing to pin', async () => {
    state.image = BUILT_IN_IMAGE
    await renderPage()

    expect(text()).toContain('Built-in')
    expect(text()).toContain('docker.io/library/python:3.12-slim')
    expect(text()).toContain('not counted against your limit')
    expect(button('Pin a tag')).toBeUndefined()
    expect(text()).not.toContain('Pin history')
  })

  it('opens SDK guidance with its short name', async () => {
    state.image = BUILT_IN_IMAGE
    await renderPage()

    await act(async () => button('View SDK example')?.click())

    expect(state.codeRef).toBe('python')
  })
})

describe('reading the image', () => {
  it('shows a loading state while the image is being read', async () => {
    state.image = undefined
    state.isLoading = true
    await renderPage()

    expect(document.querySelector('[role="status"]')?.textContent).toBe('Loading image…')
    expect([...document.querySelectorAll('a')].map((link) => link.textContent)).toContain('Images')
  })

  it('retains the cached image and retries only the failed image refresh', async () => {
    state.error = new BoxliteError('refresh failed')
    await renderPage()
    expect(document.querySelector('[role="alert"]')?.textContent).toContain(
      'Could not refresh image. Showing previously loaded data.',
    )
    expect(text()).toContain(ORG_IMAGE.name)
    expect(text()).toContain('2 pinned')
    await act(async () => button('Retry')?.click())
    expect(mocks.retryImage).toHaveBeenCalledOnce()
    expect(mocks.retryBoxes).not.toHaveBeenCalled()
  })

  it('offers retry for a failed image read without rendering the record', async () => {
    state.image = undefined
    state.error = new BoxliteError('image not found')
    await renderPage()

    expect(document.querySelector('[role="alert"]')?.textContent).toContain('Could not load image')
    await act(async () => button('Retry')?.click())
    expect(mocks.retryImage).toHaveBeenCalledOnce()
    expect(mocks.retryBoxes).not.toHaveBeenCalled()
    expect(text()).not.toContain('Tags')
    expect(button('Pin a tag')).toBeUndefined()
  })
})
