/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { OrganizationBoxUsageDto, OrganizationUsageDto } from '@boxlite-ai/api-client'
import { http, HttpResponse } from 'msw'

const BOXES = Array.from({ length: 14 }, (_, index) => ({
  boxId: `box${(0x3f1a00 + index * 9137).toString(16)}k${index}`,
  cpu: [1, 2, 4, 8][index % 4],
  memory: [1, 4, 8, 16][index % 4],
  disk: [10, 20, 40, 80][index % 4],
}))

const round6 = (value: number) => Math.round(value * 1_000_000) / 1_000_000

/** Organization archived resource usage per Box, sorted and paginated like the API. */
export function usageHandlers(apiUrl: string) {
  return [
    http.get(`${apiUrl}/organizations/:organizationId/usage/boxes`, ({ request }) => {
      const url = new URL(request.url)
      const to = Math.min(Date.parse(url.searchParams.get('to') ?? '') || Date.now(), Date.now())
      const from = Date.parse(url.searchParams.get('from') ?? '') || to - 30 * 86_400_000
      const sortByParam = url.searchParams.get('sortBy')
      const sortBy: keyof Pick<OrganizationBoxUsageDto, 'cpuHours' | 'memoryGibHours' | 'diskGibHours'> =
        sortByParam === 'memoryGibHours' || sortByParam === 'diskGibHours' ? sortByParam : 'cpuHours'
      const sortOrder = url.searchParams.get('sortOrder') === 'asc' ? 'asc' : 'desc'
      const page = Math.max(1, Number.parseInt(url.searchParams.get('page') ?? '1', 10) || 1)
      const pageSize = Math.min(100, Math.max(1, Number.parseInt(url.searchParams.get('pageSize') ?? '20', 10) || 20))
      const boxIdFilter = url.searchParams.get('boxId')?.trim() || undefined

      const stepMs = 86_400_000
      const boxHours = BOXES.map(() => ({ cpu: 0, memory: 0, disk: 0 }))
      for (let start = from; start < to; start += stepMs) {
        const end = Math.min(start + stepMs, to)
        BOXES.forEach((box, index) => {
          const share = Math.max(0, Math.sin(start / stepMs + index * 1.7))
          const runHours = (share * (end - start)) / 3_600_000
          boxHours[index].cpu += box.cpu * runHours
          boxHours[index].memory += box.memory * runHours
          boxHours[index].disk += box.disk * runHours
        })
      }

      const allBoxes: OrganizationBoxUsageDto[] = BOXES.map((box, index) => ({
        boxId: box.boxId,
        cpuHours: round6(boxHours[index].cpu),
        memoryGibHours: round6(boxHours[index].memory),
        diskGibHours: round6(boxHours[index].disk),
      }))
        .filter((box) => box.cpuHours > 0 && (!boxIdFilter || box.boxId === boxIdFilter))
        .sort((a, b) => {
          const delta = sortOrder === 'asc' ? a[sortBy] - b[sortBy] : b[sortBy] - a[sortBy]
          return delta !== 0 ? delta : a.boxId.localeCompare(b.boxId)
        })

      const sum = (pick: (value: OrganizationBoxUsageDto) => number) =>
        round6(allBoxes.reduce((total, box) => total + pick(box), 0))
      const offset = (page - 1) * pageSize

      return HttpResponse.json<OrganizationUsageDto>({
        from: new Date(from),
        to: new Date(to),
        page,
        pageSize,
        total: {
          boxCount: allBoxes.length,
          cpuHours: sum((box) => box.cpuHours),
          memoryGibHours: sum((box) => box.memoryGibHours),
          diskGibHours: sum((box) => box.diskGibHours),
        },
        items: allBoxes.slice(offset, offset + pageSize),
      })
    }),
  ]
}
