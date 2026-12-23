// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Column, Entity, Index, JoinColumn, OneToOne, PrimaryColumn } from 'typeorm'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { Box } from './box.entity'
import type { CheckpointArchive } from './checkpoint.entity'
import type { MigrationBindings } from '../utils/migration-bindings'

@Entity('box_migration')
@Index('box_migration_state_idx', ['state'])
export class BoxMigration {
  @PrimaryColumn({ name: 'boxId' }) boxId: string
  @Column({ type: 'enum', enum: BoxMigrationState }) state: BoxMigrationState
  @Column({ type: 'uuid', default: () => 'gen_random_uuid()' }) operationId: string
  @Column({ type: 'uuid', nullable: true }) sourceRunnerId: string | null
  // The target remains pinned until its candidate is reclaimed or ownership commits.
  @Column({ type: 'uuid', nullable: true }) runnerId: string | null
  @Column({ type: 'varchar', default: '' }) arcPath = ''
  @Column({ type: 'uuid', nullable: true }) exportJobId: string | null
  @Column({ type: 'uuid', nullable: true }) activeJobId: string | null
  @Column({ type: 'int', default: 0 }) targetSequence = 0
  @Column({ type: 'jsonb', nullable: true }) archive:
    | (CheckpointArchive & {
        sourceNativeId: string
        requiresAgents?: boolean
        requiresImage?: boolean
        bindings?: MigrationBindings
        platformEnv?: Record<string, string>
      })
    | null
  @Column({ type: 'varchar', nullable: true }) blockReason: string | null
  @Column({ type: 'timestamptz', default: () => 'now()' }) checkedAt: Date
  @Column({ type: 'timestamp with time zone' }) updatedAt: Date

  @OneToOne(() => Box, { onDelete: 'CASCADE' })
  @JoinColumn({ name: 'boxId' })
  box?: Box

  isUndisturbedBy(box: Box): boolean {
    return (
      box.runnerId === this.sourceRunnerId &&
      !box.pending &&
      box.state === BoxState.STOPPED &&
      box.desiredState === BoxDesiredState.STOPPED &&
      this.updatedAt?.getTime() === box.updatedAt?.getTime()
    )
  }
}
