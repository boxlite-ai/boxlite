/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { OrganizationUsageDto, UsageAmountDto } from '@boxlite-ai/api-client'
import { http, HttpResponse } from 'msw'

// The list prices the billing mock serves from /usage-prices, in cents per unit-hour.
const PRICES = { cpu: 5.04, memory: 1.44, disk: 0.018 }
const BOXES = Array.from({ length: 14 }, (_, index) => ({
  boxId: `box${(0x3f1a00 + index * 9137).toString(16)}k${index}`,
  cpu: [1, 2, 4, 8][index % 4],
  memory: [1, 4, 8, 16][index % 4],
  disk: [10, 20, 40, 80][index % 4],
}))

const amount = (cpuHours: number, memoryGibHours: number, diskGibHours: number): UsageAmountDto => {
  const costCents = {
    cpu: cpuHours * PRICES.cpu,
    memory: memoryGibHours * PRICES.memory,
    disk: diskGibHours * PRICES.disk,
    total: 0,
  }
  costCents.total = costCents.cpu + costCents.memory + costCents.disk
  return { cpuHours, memoryGibHours, diskGibHours, costCents }
}

/** Organization usage per Box, bucketed from `from` like the API: each Box runs a deterministic share of each bucket. */
export function usageHandlers(apiUrl: string) {
  return [
    http.get(`${apiUrl}/organizations/:organizationId/usage/boxes`, ({ request }) => {
      const url = new URL(request.url)
      const granularity = url.searchParams.get('granularity') === 'hour' ? 'hour' : 'day'
      const stepMs = granularity === 'hour' ? 3_600_000 : 86_400_000
      const to = Math.min(Date.parse(url.searchParams.get('to') ?? '') || Date.now(), Date.now())
      const from = Date.parse(url.searchParams.get('from') ?? '') || to - (granularity === 'hour' ? 1 : 30) * 86_400_000

      const boxHours = BOXES.map(() => ({ cpu: 0, memory: 0, disk: 0 }))
      const buckets: OrganizationUsageDto['buckets'] = []
      for (let start = from; start < to; start += stepMs) {
        const end = Math.min(start + stepMs, to)
        const bucket = { cpu: 0, memory: 0, disk: 0 }
        BOXES.forEach((box, index) => {
          const share = Math.max(0, Math.sin(start / stepMs + index * 1.7))
          const runHours = (share * (end - start)) / 3_600_000
          for (const resource of ['cpu', 'memory', 'disk'] as const) {
            bucket[resource] += box[resource] * runHours
            boxHours[index][resource] += box[resource] * runHours
          }
        })
        buckets.push({
          from: new Date(start),
          to: new Date(end),
          ...amount(bucket.cpu, bucket.memory, bucket.disk),
        })
      }

      const boxes = BOXES.map((box, index) => ({
        boxId: box.boxId,
        ...amount(boxHours[index].cpu, boxHours[index].memory, boxHours[index].disk),
      })).filter((box) => box.cpuHours > 0)
      const sum = (pick: (value: UsageAmountDto) => number) => boxes.reduce((total, box) => total + pick(box), 0)
      return HttpResponse.json<OrganizationUsageDto>({
        from: new Date(from),
        to: new Date(to),
        granularity,
        total: amount(
          sum((box) => box.cpuHours),
          sum((box) => box.memoryGibHours),
          sum((box) => box.diskGibHours),
        ),
        boxes,
        buckets,
      })
    }),
  ]
}
