/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { BadRequestException } from '@nestjs/common'
import { validateSync } from 'class-validator'
import type { IncomingHttpHeaders } from 'node:http'
import { proxyName } from '../box/outbound-proxy/proxy-registration.input'
import { OutboundNetworkSpecDto } from './dto/create-box.dto'

// Replays bypass controller pipes. Validate the original shape before any
// defaults or class transformation can erase an extra member.
export function validateOutboundPut(body: unknown, headers: IncomingHttpHeaders): void {
  if (
    headers['if-match'] !== undefined ||
    headers['x-boxlite-outbound-revision'] !== undefined ||
    headers['x-boxlite-box-updated-at-ms'] !== undefined
  ) {
    throw new BadRequestException('Outbound update does not accept client version headers')
  }
  if (!body || typeof body !== 'object' || Array.isArray(body))
    throw new BadRequestException('Expected outbound object')
  const keys = Object.keys(body)
  if ('proxy' in body && keys.length === 1 && keys[0] === 'proxy') {
    if (body.proxy !== null) proxyName(body.proxy)
    return
  }
  if (
    !keys.includes('mode') ||
    keys.some((key) => key !== 'mode' && key !== 'allow_net' && key !== 'deny_net' && key !== 'udp') ||
    ('udp' in body && body.udp === 'proxy' && (!('mode' in body) || body.mode !== 'enabled')) ||
    ('deny_net' in body && !Array.isArray(body.deny_net)) ||
    ('allow_net' in body && !Array.isArray(body.allow_net))
  ) {
    throw new BadRequestException('Supply only a proxy binding or a complete outbound policy')
  }
  if (validateSync(Object.assign(new OutboundNetworkSpecDto(), body)).length) {
    throw new BadRequestException('Invalid outbound policy')
  }
}
