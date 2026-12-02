/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Optional } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { createHash, createHmac, randomBytes, timingSafeEqual } from 'crypto'
import { TypedConfigService } from '../../config/typed-config.service'

export const ATTACH_TICKET_TTL_SECONDS = 30

/** Who may attach, and to which execution. The ticket authorizes nothing else. */
export type AttachTicketGrant = {
  userId: string
  organizationId: string
  boxId: string
  execId: string
  /** The API key that bought the ticket, if any: it, not the user's role, authorizes the attach. */
  apiKeyHash?: string
  userRole?: string
  userEmail?: string
}

/**
 * One-time credentials for the attach WebSocket. A browser cannot set an
 * `Authorization` header on `new WebSocket`, so the dashboard trades its bearer
 * for a ticket over HTTPS and puts the ticket in the attach URL.
 *
 * A URL can end up in access logs, so a ticket is single-use (`GETDEL`), lives
 * 30 seconds, and is stored only as its SHA-256 hash.
 */
@Injectable()
export class AttachTicketService {
  constructor(
    @InjectRedis() private readonly redis: Redis,
    @Optional() private readonly configService?: TypedConfigService,
  ) {}

  async issue(grant: AttachTicketGrant): Promise<string> {
    const secret = this.signingSecret()
    if (secret) {
      const payload = Buffer.from(
        JSON.stringify({ ...grant, expiresAt: Date.now() + ATTACH_TICKET_TTL_SECONDS * 1000 }),
      ).toString('base64url')
      const signature = createHmac('sha256', secret).update(payload).digest('base64url')
      return `v1.${payload}.${signature}`
    }
    const ticket = randomBytes(32).toString('base64url')
    await this.redis.set(this.key(ticket), JSON.stringify(grant), 'EX', ATTACH_TICKET_TTL_SECONDS)
    return ticket
  }

  /** The grant for `ticket`, at most once for opaque tickets; signed grants expire in 30 seconds. */
  async consume(ticket: string): Promise<AttachTicketGrant | null> {
    const secret = this.signingSecret()
    if (secret && ticket.startsWith('v1.')) {
      const [version, payload, supplied] = ticket.split('.')
      if (version !== 'v1' || !payload || !supplied) return null
      const expected = createHmac('sha256', secret).update(payload).digest()
      const suppliedBytes = Buffer.from(supplied, 'base64url')
      if (expected.length !== suppliedBytes.length || !timingSafeEqual(expected, suppliedBytes)) return null
      try {
        const grant = JSON.parse(Buffer.from(payload, 'base64url').toString()) as AttachTicketGrant & {
          expiresAt?: number
        }
        if (typeof grant.expiresAt !== 'number' || grant.expiresAt <= Date.now()) return null
        const { expiresAt: _expiresAt, ...value } = grant
        return value
      } catch {
        return null
      }
    }
    const stored = await this.redis.getdel(this.key(ticket))
    return stored ? (JSON.parse(stored) as AttachTicketGrant) : null
  }

  private signingSecret(): string | undefined {
    return process.env.BOXLITE_ATTACH_GRANT_SECRET || this.configService?.get('proxy.apiKey') || undefined
  }

  private key(ticket: string): string {
    return `attach-ticket:${createHash('sha256').update(ticket).digest('hex')}`
  }
}
