/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { AuditLog } from '@boxlite-ai/api-client'
import { describe, expect, it } from 'vitest'
import { getResult } from './AuditLogDetailsSheet'

describe('getResult', () => {
  it.each([
    [200, 'Succeeded'],
    [399, 'Succeeded'],
    [400, 'Failed'],
    [500, 'Failed'],
    [0, 'Unknown'],
    [undefined, 'Unknown'],
    [null, 'Unknown'],
  ] as const)('reads status %s as %s', (statusCode, expected) => {
    expect(getResult({ statusCode } as unknown as AuditLog)).toBe(expected)
  })
})
