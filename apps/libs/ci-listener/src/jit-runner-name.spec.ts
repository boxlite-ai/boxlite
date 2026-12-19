/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createJitRunnerIdentity, isJitRunnerName, parseJitRunnerName } from './jit-runner-name'

describe('JIT runner names', () => {
  it('recovers the original allocation ID from a newly generated Box and runner name', () => {
    const { id, name } = createJitRunnerIdentity()
    expect(id).toMatch(/^[a-f0-9]{32}$/)
    expect(name).toBe('ci-jit-' + id)
    expect(parseJitRunnerName(name)).toBe(id)
    expect(isJitRunnerName(name)).toBe(true)
  })

  it('recognizes stored names and rejects other shapes at the same boundary', () => {
    const id = '01a3456789abcdef01a3456789abcdef'
    expect(parseJitRunnerName('ci-jit-' + id)).toBe(id)
    for (const invalid of [
      null,
      id,
      'other-' + id,
      'ci-jit-' + id.slice(1),
      'ci-jit-' + id + '0',
      'ci-jit-' + id.toUpperCase(),
      'ci-jit-' + id + '\n',
    ]) {
      expect(parseJitRunnerName(invalid)).toBeUndefined()
      expect(isJitRunnerName(invalid)).toBe(false)
    }
  })
})
