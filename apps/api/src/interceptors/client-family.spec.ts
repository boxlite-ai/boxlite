/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { clientFamily } from './client-family'

it.each([
  ['node', 'node'],
  ['axios/1.7.2', 'node'],
  ['Bun/1.2.0', 'node'],
  ['python-httpx/0.27.0', 'python'],
  ['Python/3.12 aiohttp/3.10', 'python'],
  ['Go-http-client/2.0', 'go'],
  ['curl/8.7.1', 'curl'],
  ['Mozilla/5.0 (Macintosh)', 'browser'],
  ['boxlite-cli/0.9.0', 'boxlite'],
  ['nodeless-acme-internal', 'other'],
  ['acme-secret-project curl/8', 'other'],
  ['', 'none'],
  [undefined, 'none'],
])('reduces %j to %s', (userAgent, family) => expect(clientFamily(userAgent)).toBe(family))
