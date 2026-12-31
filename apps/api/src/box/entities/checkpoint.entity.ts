// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Check, Column, CreateDateColumn, Entity, Index, PrimaryColumn, UpdateDateColumn } from 'typeorm'
import { Box } from './box.entity'
import { BoxState } from '../enums/box-state.enum'
import type { NetworkRateLimitRequest } from '../services/per-box-limits'

export type CheckpointKind = 'disk' | 'full'
export type CheckpointState = 'creating' | 'ready' | 'failed' | 'deleting'
export type CheckpointProxy = {
  organizationId: string
  registrationId: string
  udp: 'blocked' | 'proxy'
}
export type CheckpointEnvironment = Pick<
  Box,
  | 'image'
  | 'imageIsOrgOwned'
  | 'region'
  | 'class'
  | 'cpu'
  | 'mem'
  | 'memoryMib'
  | 'disk'
  | 'gpu'
  | 'osUser'
  | 'runAsUser'
  | 'privileged'
  | 'workingDir'
  | 'entrypoint'
  | 'cmd'
  | 'env'
  | 'labels'
  | 'inboundEnabled'
  | 'outboundEnabled'
  | 'outboundAllowNet'
  | 'outboundDenyNet'
  | 'autoStop'
  | 'autoDelete'
  | 'autoResume'
> & {
  outboundProxy?: CheckpointProxy
  /** The caller's explicit bandwidth only. Platform values are re-derived from today's policy on restore. */
  networkRateLimitRequested?: NetworkRateLimitRequest | null
}

/** Mirrors runner/pkg/checkpoint.Artifact; immutable once an export is accepted. */
export interface CheckpointArchive {
  checkpointId: string
  exportJobId: string
  sourceBoxId: string
  arcPath: string
  sizeBytes: number
  sha256: string
  pinnedImage: string
  kind?: CheckpointKind
  memorySizeBytes?: number
}

@Entity('checkpoint')
@Check('checkpoint_state_check', `"state" IN ('creating','ready','failed','deleting')`)
@Index('checkpoint_creating_job_idx', ['activeJobId'], { where: `"state" = 'creating'` })
@Check('checkpoint_kind_check', `"kind" IN ('disk','full')`)
@Check('checkpoint_memory_size_bytes_check', `"memorySizeBytes" IS NULL OR "memorySizeBytes" >= 0`)
@Index('checkpoint_org_name_key', ['organizationId', 'name'], { unique: true })
@Index('checkpoint_active_job_key', ['activeJobId'], { unique: true, where: '"activeJobId" IS NOT NULL' })
export class Checkpoint {
  @PrimaryColumn('uuid') id: string
  @Column('uuid') organizationId: string
  @Column() name: string
  // Historical source identity, deliberately without a source box foreign key.
  @Column() sourceBoxId: string
  @Column('uuid') sourceRunnerId: string
  @Column({ type: 'varchar', nullable: true }) sourceCpuModel: string | null
  @Column({ type: 'varchar', nullable: true }) sourceCpuFingerprint: string | null
  @Column('varchar') sourceState: BoxState
  @Column({ type: 'varchar', default: 'creating' }) state: CheckpointState
  @Column({ type: 'varchar', default: 'disk' }) kind: CheckpointKind
  @Column({
    type: 'bigint',
    nullable: true,
    transformer: { to: (v: number | null) => v, from: (v: string | null) => (v === null ? null : Number(v)) },
  })
  memorySizeBytes: number | null
  @Column() arcPath: string
  @Column({ type: 'uuid', nullable: true }) exportJobId: string | null
  @Column({ type: 'uuid', nullable: true }) activeJobId: string | null
  @Column('jsonb') environment: CheckpointEnvironment
  @Column({ type: 'jsonb', nullable: true }) archive: CheckpointArchive | null
  @Column({ type: 'text', nullable: true }) errorReason: string | null
  @CreateDateColumn({ type: 'timestamptz' }) createdAt: Date
  @UpdateDateColumn({ type: 'timestamptz' }) updatedAt: Date
}
