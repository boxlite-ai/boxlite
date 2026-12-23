// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync, writeFileSync } from 'node:fs'
import { syncBuiltinESMExports } from 'node:module'
import { join } from 'node:path'
import timers from 'node:timers/promises'
import targets from '../targets.json' with { type: 'json' }

// This preload runs only in the CLI child. Skip the Management API rate limit delay.
const delay = timers.setTimeout
timers.setTimeout = (ms, ...args) => delay(ms === 525 ? 0 : ms, ...args)
syncBuiltinESMExports()

const target = targets.prod
const file = join(process.env.RUNNER_TEMP, 'tenant.json')
const tenant = JSON.parse(readFileSync(file, 'utf8'))
const { resources, writes } = tenant
globalThis.fetch = async (url, init) => {
  const { origin, pathname } = new URL(url)
  if (origin === target.apiOrigin || origin === target.stackOrigin) {
    assert.equal(process.argv.at(-1), '--apply')
    if (origin === target.apiOrigin)
      return Response.json({ dashboardUrl: target.stackOrigin, oidc: { issuer: target.publicOidcIssuer } })
    return new Response(readFileSync(join(import.meta.dirname, '../../../dashboard/public', pathname)), {
      headers: {
        'content-type': pathname.endsWith('.png') ? 'image/png' : 'font/woff2',
        'access-control-allow-origin': '*',
      },
    })
  }
  assert.equal(origin, 'https://' + target.auth0TenantDomain)
  if (pathname === '/oauth/token') return Response.json({ access_token: 'fixture-access' })
  if (init.method === 'GET') return Response.json(resources[pathname])
  const path = pathname === '/api/v2/branding/themes/thm_1' ? '/api/v2/branding/themes/default' : pathname
  const body = JSON.parse(init.body)
  if (init.method === 'PATCH') Object.assign(resources[path], body)
  else {
    assert.equal(init.method, 'PUT')
    resources[path] = body
  }
  writes.push(pathname)
  writeFileSync(file, JSON.stringify(tenant))
  // The fourth update committed remotely, but its response never reaches the client.
  if (writes.length === 4 && process.argv.at(-1) === '--apply') process.kill(process.pid, 'SIGKILL')
  return new Response(null, { status: 204 })
}
