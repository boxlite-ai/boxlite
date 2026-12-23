/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { BadRequestException } from '@nestjs/common'
import { lookup } from 'node:dns/promises'
import { isIP } from 'node:net'
import { isFQDN } from 'class-validator'
import * as ipaddr from 'ipaddr.js'

export function parseCallbackUrl(value: string): URL {
  const invalid = new BadRequestException('Enter a public HTTPS URL without credentials or a fragment.')
  if (typeof value !== 'string' || value.length > 2048 || !/^https:\/\//i.test(value) || /[\s\\#]/.test(value))
    throw invalid
  const url = URL.parse(value)
  if (!url || url.username || url.password || url.href.length > 2048) throw invalid
  const host = url.hostname.replace(/^\[|\]$/g, '')
  if (
    isIP(host)
      ? ipaddr.process(host).range() !== 'unicast'
      : !isFQDN(host) || /\.(localhost|local|internal|home\.arpa)$/i.test(host)
  )
    throw invalid
  return url
}

// Svix owns the outgoing HTTP connection and enforces its network policy at delivery time.
export async function validateCallbackUrl(value: string): Promise<string> {
  const url = parseCallbackUrl(value)
  if (!isIP(url.hostname.replace(/^\[|\]$/g, ''))) {
    const addresses = await lookup(url.hostname, { all: true }).catch(() => [])
    if (!addresses.length || addresses.some(({ address }) => ipaddr.process(address).range() !== 'unicast')) {
      throw new BadRequestException('The callback hostname must resolve to public addresses.')
    }
  }
  return url.href
}
