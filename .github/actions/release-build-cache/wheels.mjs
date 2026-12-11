// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'

export function linuxAcceptanceWheel(tag) {
  return 'boxlite-' + tag.slice(1) + '-cp312-cp312-manylinux_2_28_x86_64.whl'
}

export function wheelPlatform(id, tag) {
  const match = /^(cp\d+)(t?)-(manylinux|macosx)_(x86_64|aarch64|arm64)$/.exec(id)
  assert.ok(match, 'Unsupported wheel identifier: ' + id)
  const [, python, threading, platform, arch] = match
  const prefix = 'boxlite-' + tag.slice(1) + '-' + python + '-' + python + threading + '-'
  const onPlatform = name => name.slice(0, -4).split('-').at(-1).split('.').some(part =>
    part.startsWith(platform + '_') && part.endsWith('_' + arch))
  return { onPlatform, matches: name => name.startsWith(prefix) && onPlatform(name) }
}

export function selectWheels(tag, unit, identifiers, names) {
  if (!identifiers?.length) return []
  const required = identifiers.map(id => wheelPlatform(id, tag))
  const files = names.filter(name => name.endsWith('.whl') && required.some(id => id.matches(name)))
  if (!required.every(id => files.some(id.matches))) return []
  if (unit === 'wheels-linux-x64-gnu' && !files.includes(linuxAcceptanceWheel(tag))) return []
  return files
}
