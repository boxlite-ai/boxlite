/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Column, CreateDateColumn, Entity, Index, PrimaryColumn, UpdateDateColumn } from 'typeorm'

export type CallbackState = 'pending' | 'active' | 'failed' | 'conflict'

@Entity('organization_webhook')
@Index('organization_webhook_due', ['nextRetryAt'], { where: '"nextRetryAt" IS NOT NULL' })
export class OrganizationWebhook {
  @PrimaryColumn('uuid')
  organizationId: string

  // Both URLs are encrypted. Delivery may continue to the last confirmed URL during a retry.
  @Column('text')
  url: string

  @Column('text', { nullable: true })
  appliedUrl: string | null

  @Column('varchar', { nullable: true })
  svixEndpointId: string | null

  @Column('varchar')
  syncStatus: CallbackState

  @Column('int')
  revision: number

  @Column('varchar', { nullable: true })
  lastErrorCode: string | null

  @Column('int', { default: 0 })
  retries: number

  @Column('timestamptz', { nullable: true })
  nextRetryAt: Date | null

  @CreateDateColumn({ type: 'timestamptz' })
  createdAt: Date

  @UpdateDateColumn({ type: 'timestamptz' })
  updatedAt: Date
}
