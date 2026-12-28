// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { HttpException } from '@nestjs/common'
import type { LookupAddress } from 'node:dns'
import { type IncomingMessage, type OutgoingHttpHeaders, request as httpRequest } from 'node:http'
import { request as httpsRequest } from 'node:https'
import type { LookupFunction } from 'node:net'
import { addressesOf, isInternal } from '../common/utils/public-address'

export type ProviderRequest = {
  url: string
  method: string
  headers: OutgoingHttpHeaders
  body?: Buffer[]
  signal: AbortSignal
  /** Set when a person chose any part of the address. It may then only lead to a public server. */
  guarded: boolean
}

/** Node's own client: it follows no redirect, and neither times out a long thought nor unpacks the answer. */
export async function sendToProvider(request: ProviderRequest): Promise<IncomingMessage> {
  const { method, headers, body = [], signal, guarded } = request
  const url = new URL(request.url)
  const lookup = guarded ? await publicLookup(url, signal) : undefined
  const size = body.reduce((sum, chunk) => sum + chunk.length, 0)
  return new Promise((resolve, reject) => {
    const send = url.protocol === 'https:' ? httpsRequest : httpRequest
    const sent = send(
      url,
      { method, headers: { ...headers, ...(size && { 'content-length': size }) }, signal, lookup },
      (answer) => {
        const status = answer.statusCode ?? 0
        if (status < 300 || status >= 400) return resolve(answer)
        answer.destroy()
        reject(unreachable())
      },
    )
    sent.on('error', () => reject(unreachable()))
    for (const chunk of body) sent.write(chunk)
    sent.end()
  })
}

const unreachable = () => new HttpException('Could not reach the model provider. Try again.', 502)

/** Resolves the name once and pins the connection to the result, so a later DNS change has no effect. */
async function publicLookup({ protocol, hostname }: URL, signal: AbortSignal): Promise<LookupFunction> {
  // A lookup cannot be stopped, but nobody has to wait for it.
  const givenUp = new Promise<LookupAddress[]>((resolve) => {
    if (signal.aborted) resolve([])
    signal.addEventListener('abort', () => resolve([]), { once: true })
  })
  // A URL writes an IPv6 address in brackets.
  const found = addressesOf(hostname.replace(/^\[|\]$/g, '')).catch((): LookupAddress[] => [])
  const addresses = await Promise.race([givenUp, found])
  if (!addresses.length) throw unreachable()
  if (protocol !== 'https:' || addresses.some(isInternal))
    throw new HttpException('This address is not a public HTTPS server.', 400)
  return (_, { all }, done) => (all ? done(null, addresses) : done(null, addresses[0].address, addresses[0].family))
}
