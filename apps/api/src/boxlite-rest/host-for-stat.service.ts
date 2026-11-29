/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable } from '@nestjs/common'
import { networkInterfaces } from 'node:os'
import { isIP } from 'node:net'

const PUBLIC_IP_URL = 'https://api.ipify.org'
const METADATA_IP_URL =
  'http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/access-configs/0/external-ip'
const LOOKUP_TIMEOUT_MS = 500

@Injectable()
export class HostForStatService {
  private host?: Promise<string>
  private readonly fetchImpl: typeof fetch = fetch
  private readonly interfaceProvider: typeof networkInterfaces = networkInterfaces

  get(): Promise<string> {
    this.host ??= this.resolve()
    return this.host
  }

  private async resolve(): Promise<string> {
    const [egress, metadata] = await Promise.allSettled([
      this.readIp(PUBLIC_IP_URL),
      this.readIp(METADATA_IP_URL, { headers: { 'Metadata-Flavor': 'Google' } }),
    ])
    if (egress.status === 'fulfilled') return egress.value
    if (metadata.status === 'fulfilled') return metadata.value
    return this.localAddress()
  }

  private async readIp(url: string, init: RequestInit = {}): Promise<string> {
    const response = await this.fetchImpl(url, {
      ...init,
      signal: AbortSignal.timeout(LOOKUP_TIMEOUT_MS),
      cache: 'no-store',
      redirect: 'error',
    })
    if (!response.ok) throw new Error(`IP lookup returned HTTP ${response.status}`)
    const address = (await response.text()).trim()
    if (!isIP(address)) throw new Error('IP lookup returned an invalid address')
    return address
  }

  private localAddress(): string {
    const addresses = Object.values(this.interfaceProvider()).flat()
    return addresses.find((entry) => entry && !entry.internal && entry.family === 'IPv4')?.address ?? '127.0.0.1'
  }
}
