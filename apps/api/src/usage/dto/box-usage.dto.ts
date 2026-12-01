/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

/** One archived usage period with the allocation the usage export billed for it. */
export type BoxUsagePeriodDto = {
  start_at: string
  end_at: string
  cpu: number
  memory_gib: number
  disk_gib: number
}

export type BoxUsageDto = {
  box_id: string
  periods: BoxUsagePeriodDto[]
}
