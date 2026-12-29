/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Column, Entity, PrimaryColumn } from 'typeorm'
import type { DiskReading } from '../services/runner-disk-expansion-policy'

/**
 * One usage sample of a runner's data disk, bucketed by the expansion cron's
 * sampling interval. The peak supports historical inspection. Only the
 * ordered minute readings can establish continuity for expansion.
 */
@Entity()
export class RunnerDiskUsageSample {
  @PrimaryColumn('uuid')
  runnerId: string

  /** Bucket start, truncated to the sampling interval. */
  @PrimaryColumn({ type: 'timestamp with time zone' })
  bucketAt: Date

  /** Filesystem `used` (df) as reported in currentAllocatedDiskGiB. */
  @Column('double precision')
  usedGiB: number

  /** Filesystem total (diskGiB) at the time of the sample. */
  @Column('double precision')
  capacityGiB: number

  @Column({ type: 'jsonb', nullable: true })
  recent: DiskReading[] | null
}
