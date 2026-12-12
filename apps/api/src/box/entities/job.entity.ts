/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Column,
  CreateDateColumn,
  Entity,
  Index,
  PrimaryGeneratedColumn,
  UpdateDateColumn,
  VersionColumn,
} from 'typeorm'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { v4 } from 'uuid'

@Entity()
@Index(['status', 'createdAt'])
@Index('idx_job_runner_status_created_at', ['runnerId', 'status', 'createdAt'])
@Index('idx_job_in_progress_updated_at', ['updatedAt'], { where: `"status" = 'IN_PROGRESS'` })
@Index('idx_job_resource_created_at', ['resourceType', 'resourceId', 'createdAt'])
@Index('idx_job_protected_checkpoint_claim', { synchronize: false })
@Index('idx_job_protected_checkpoint_reconcile', { synchronize: false })
@Index('IDX_UNIQUE_INCOMPLETE_JOB', ['resourceType', 'resourceId', 'runnerId'], {
  unique: true,
  where: `"completedAt" IS NULL`,
})
// FIXME: Add this once https://github.com/typeorm/typeorm/issues/11714 is resolved
// @Check(
//   'VALIDATE_JOB_TYPE',
//   `"type" IN (${Object.values(JobType)
//     .map((v) => `'${v}'`)
//     .join(', ')})`,
// )
export class Job {
  @PrimaryGeneratedColumn('uuid')
  id: string

  @VersionColumn()
  version: number

  @Column({
    type: 'character varying',
  })
  type: JobType

  @Column({
    type: 'enum',
    enum: JobStatus,
    default: JobStatus.PENDING,
  })
  status: JobStatus

  @Column()
  runnerId: string

  @Column({
    type: 'enum',
    enum: ResourceType,
  })
  resourceType: ResourceType

  @Column()
  resourceId: string

  @Column({
    nullable: true,
  })
  payload: string | null

  @Column({
    nullable: true,
  })
  resultMetadata: string | null

  @Column({
    type: 'jsonb',
    nullable: true,
  })
  traceContext: Record<string, string> | null

  @Column({ type: 'boolean', default: false, select: false })
  completeOutboundReconciling: boolean

  @Column({ type: 'boolean', default: false })
  checkpointCleanupRequired: boolean

  @Column({
    nullable: true,
    type: 'text',
  })
  errorMessage: string | null

  /**
   * A direct CREATE_BOX dispatch is inserted IN_PROGRESS before its POST
   * resolves. While true, the row stays invisible to the startup recovery
   * listing, so the replay can never claim a job whose dispatch the intake
   * may not have answered yet. Only the adapter clears it, when the dispatch
   * resolves: the intake's 202, an ambiguous outcome, or the fallback requeue
   * in the same UPDATE as PENDING. A row that leaves IN_PROGRESS another way
   * keeps the flag, which is harmless because the listing only filters
   * IN_PROGRESS rows. Polled jobs never set it.
   */
  @Column({ type: 'boolean', default: false })
  directDispatching = false

  @Column({
    nullable: true,
    type: 'timestamp with time zone',
  })
  startedAt: Date | null

  @Column({
    nullable: true,
    type: 'timestamp with time zone',
  })
  completedAt: Date | null

  @CreateDateColumn({
    type: 'timestamp with time zone',
  })
  createdAt: Date

  @UpdateDateColumn({
    type: 'timestamp with time zone',
  })
  updatedAt: Date

  constructor(params: {
    id?: string
    type: JobType
    status?: JobStatus
    runnerId: string
    resourceType: ResourceType
    resourceId: string
    payload?: string | null
    traceContext?: Record<string, string> | null
    errorMessage?: string | null
    startedAt?: Date | null
    completedAt?: Date | null
  }) {
    this.id = params.id || v4()
    this.version = 1
    this.type = params.type
    this.status = params.status || JobStatus.PENDING
    this.runnerId = params.runnerId
    this.resourceType = params.resourceType
    this.resourceId = params.resourceId
    this.payload = params.payload || null
    this.traceContext = params.traceContext || null
    this.errorMessage = params.errorMessage || null
    this.startedAt = params.startedAt || null
    this.completedAt = params.completedAt || null
    this.createdAt = new Date()
    this.updatedAt = new Date()
  }

  getPayload<T = Record<string, any>>(): T | null {
    if (!this.payload) {
      return null
    }

    try {
      return JSON.parse(this.payload)
    } catch {
      return null
    }
  }

  getResultMetadata(): Record<string, any> | null {
    if (!this.resultMetadata) {
      return null
    }

    try {
      return JSON.parse(this.resultMetadata)
    } catch {
      return null
    }
  }
}
