/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { http, HttpResponse } from 'msw'
import type { SecretMetadata, SecretSpec } from '@/api/secret-types'

function normalizeSecretName(name: string) {
  return name.replaceAll(/[^a-zA-Z0-9_]/gu, '_').toUpperCase()
}

export function secretHandlers() {
  const records = new Map<string, SecretMetadata[]>()

  function organization(request: Request) {
    return request.headers.get('X-BoxLite-Organization-ID')
  }

  return [
    // Match the API path across mock targets, including the dev proxy.
    http.get(/\/(?:api\/)?v1\/secrets\/?$/, ({ request }) => {
      const org = organization(request)
      if (!org) return HttpResponse.json({}, { status: 400 })

      const params = new URL(request.url).searchParams
      const pageSize = Number(params.get('pageSize') ?? 100)
      const token = params.get('pageToken')
      const secrets = records.get(org) ?? []
      const start = token ? secrets.findIndex(({ id }) => id === token) + 1 : 0
      if (!Number.isInteger(pageSize) || pageSize < 1 || pageSize > 100 || (token && start === 0))
        return HttpResponse.json({}, { status: 400 })

      const page = secrets.slice(start, start + pageSize)
      const next = start + page.length < secrets.length ? page.at(-1)?.id : undefined
      return HttpResponse.json({ secrets: page, next_page_token: next })
    }),
    http.post(/\/(?:api\/)?v1\/secrets\/?$/, async ({ request }) => {
      const org = organization(request)
      const spec = (await request.json().catch(() => null)) as SecretSpec | null
      if (!org || !spec?.name || !spec.hosts?.length || !spec.headers) return HttpResponse.json({}, { status: 400 })

      const { name, hosts, headers, placeholder = `<BOXLITE_SECRET:${name}>` } = spec
      const secrets = records.get(org) ?? []
      const normalizedName = normalizeSecretName(name)
      if (secrets.some((secret) => normalizeSecretName(secret.name) === normalizedName))
        return HttpResponse.json({}, { status: 409 })

      const id = crypto.randomUUID()
      records.set(org, [{ id, name, hosts, headers, placeholder }, ...secrets])
      return HttpResponse.json({ id, name }, { status: 201 })
    }),
    http.delete(/\/(?:api\/)?v1\/secrets\/[^/]+\/?$/, ({ request }) => {
      const org = organization(request)
      if (!org) return new HttpResponse(null, { status: 400 })

      const id = new URL(request.url).pathname.split('/').filter(Boolean).at(-1)
      const secrets = records.get(org) ?? []
      const remaining = secrets.filter((secret) => secret.id !== id)
      if (remaining.length === secrets.length) return new HttpResponse(null, { status: 404 })

      records.set(org, remaining)
      return new HttpResponse(null, { status: 204 })
    }),
  ]
}
