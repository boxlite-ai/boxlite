/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { Controller, Get, Headers, Res, ServiceUnavailableException, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { Response } from 'express'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { ProxyGuard } from '../guards/proxy.guard'
import { BillingSnapshots } from '../services/billing-snapshots'

@ApiExcludeController()
@UseGuards(CombinedAuthGuard, ProxyGuard)
@Controller('internal/box-billing')
export class BillingSnapshotController {
  constructor(private readonly snapshots: BillingSnapshots) {}

  @Get('negative-organizations')
  async read(@Headers('if-none-match') etag: string | undefined, @Res() response: Response): Promise<void> {
    const known = /^"([^"]+)"$/.exec(etag ?? '')?.[1]
    const snapshot = await this.snapshots.admission(known).catch(() => null)
    response.setHeader('Cache-Control', 'private, no-store')
    if (!snapshot) throw new ServiceUnavailableException('Billing snapshot unavailable')
    if (snapshot === 'unchanged') {
      response.setHeader('ETag', etag!)
      response.status(304).end()
      return
    }
    response.setHeader('ETag', `"${snapshot.version}"`)
    response.json(snapshot)
  }
}
