// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { setupServer } from 'msw/node'
import { expect, it, vi } from 'vitest'

it('handles mock secret requests locally and only lists metadata for the selected organization', async () => {
  const url = 'https://dashboard-mock.test/api'
  vi.stubEnv('VITE_API_URL', url)
  const { handlers } = await import('@/mocks/handlers')
  const server = setupServer(...handlers)
  server.listen({ onUnhandledRequest: 'error' })
  try {
    const path = url + '/v1/secrets'
    const headers = { 'X-BoxLite-Organization-ID': 'mock-org-a', 'Content-Type': 'application/json' }
    const value = 'synthetic-credential-for-mock-test'
    const create = await fetch(path, {
      method: 'POST',
      headers,
      body: JSON.stringify({
        name: 'registry',
        hosts: ['registry.example.test'],
        headers: { Authorization: 'Bearer {value}' },
        value,
      }),
    })
    expect(create.status).toBe(201)
    const { id } = await create.json()
    expect(id).toBeTruthy()
    const list = await fetch(path, { headers })
    const text = await list.text()
    expect(text).not.toContain(value)
    expect(JSON.parse(text).secrets).toMatchObject([{ id, name: 'registry', hosts: ['registry.example.test'] }])

    const other = { 'X-BoxLite-Organization-ID': 'mock-org-b' }
    expect(await (await fetch(path, { headers: other })).json()).toEqual({ secrets: [] })
    const record = path + '/' + id
    expect((await fetch(record, { method: 'DELETE', headers: other })).status).toBe(404)
    expect((await fetch(record, { method: 'DELETE', headers })).status).toBe(204)
    expect(await (await fetch(path, { headers })).json()).toEqual({ secrets: [] })
  } finally {
    server.close()
    vi.unstubAllEnvs()
  }
})

it('treats hyphens and underscores in secret names as equivalent within an organization', async () => {
  const { secretHandlers } = await import('@/mocks/secret-handlers')
  const server = setupServer(...secretHandlers())
  server.listen({ onUnhandledRequest: 'error' })
  try {
    const path = 'https://dashboard-mock.test/api/v1/secrets'
    const create = (name: string, organization = 'mock-org-a') =>
      fetch(path, {
        method: 'POST',
        headers: { 'X-BoxLite-Organization-ID': organization, 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name,
          hosts: ['registry.example.test'],
          headers: { Authorization: 'Bearer {value}' },
          value: 'synthetic-credential-for-mock-test',
        }),
      })
    expect((await create('my-key')).status).toBe(201)
    expect((await create('my_key')).status).toBe(409)
    expect((await create('my_key', 'mock-org-b')).status).toBe(201)
  } finally {
    server.close()
  }
})
