// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

describe('migration transfer limit', () => {
  function read(value?: string) {
    const env = { ...process.env }
    if (value === undefined) delete env.MAX_CONCURRENT_MIGRATIONS_PER_RUNNER
    else env.MAX_CONCURRENT_MIGRATIONS_PER_RUNNER = value
    jest.replaceProperty(process, 'env', env)
    jest.resetModules()
    return require('./configuration').configuration.maxConcurrentMigrationsPerRunner
  }

  afterEach(() => {
    jest.restoreAllMocks()
    jest.resetModules()
  })

  it('defaults to two transfers per runner', () => expect(read()).toBe(2))
  it('accepts one transfer per runner', () => expect(read('1')).toBe(1))
  it.each(['0', '-1', '1.5', '2jobs', '9007199254740992'])('rejects %s at startup', (value) => {
    expect(() => read(value)).toThrow('MAX_CONCURRENT_MIGRATIONS_PER_RUNNER')
  })
})
