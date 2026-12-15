// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import { createHash } from 'node:crypto'

export function cacheKey(record) {
  return 'release-output-v2-' + createHash('sha256').update(record).digest('hex')
}

export function validUnit(unit) {
  if (unit === 'runner') return true
  if (typeof unit !== 'string' || /[/\\\p{Cc}]/u.test(unit)) return false
  const match = /^(?:runtime|c|wheels|node|ghcr)-(.+)$/su.exec(unit)
  return Boolean(match && match[1] !== '.' && match[1] !== '..')
}
