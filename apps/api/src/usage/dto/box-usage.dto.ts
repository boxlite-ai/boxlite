/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

export type BoxUsageLineDto = {
  item: 'cpu' | 'gpu' | 'memory' | 'disk'
  quantity: string
  unit: 'vcpu_second' | 'gpu_second' | 'gib_second'
  start: string
  end: string
}

export type BoxUsageDto = {
  box_id: string
  lines: BoxUsageLineDto[]
}
