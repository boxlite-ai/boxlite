/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { unitSeconds } from './box-usage.service'

describe('unitSeconds', () => {
  it.each([
    ['1', 15_000, '15'],
    ['0.5', 1_500, '0.75'],
    ['0.1', 1, '0.0001'],
    ['0.000000000001', 1, '0.000000000000001'],
    ['3', 0, '0'],
    ['1000000000000000', 86_400_000, '86400000000000000000'],
  ])('%s for %d ms is %s', (quantity, milliseconds, expected) => {
    expect(unitSeconds(quantity, milliseconds)).toBe(expected)
  })
})
