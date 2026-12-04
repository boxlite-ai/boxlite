describe('create/exec optimization defaults', () => {
  const names = [
    'BOX_CREATION_QUOTA_REDIS_ENABLED',
    'BOX_CREATION_SPECULATIVE_CREATE_ENABLED',
    'RUNNER_DIRECT_CREATE_ENABLED',
  ] as const
  const original = new Map(names.map((name) => [name, process.env[name]]))

  afterEach(() => {
    for (const name of names) {
      const value = original.get(name)
      if (value === undefined) delete process.env[name]
      else process.env[name] = value
    }
    jest.resetModules()
  })

  function read() {
    for (const name of names) delete process.env[name]
    jest.resetModules()
    return require('./configuration').configuration
  }

  it('enables Redis quota and disables speculative/direct creation by default', () => {
    const config = read()

    expect(config.boxCreationQuota.redisEnabled).toBe(true)
    expect(config.boxCreationSpeculativeCreate.enabled).toBe(false)
    expect(config.runnerDirectCreate.enabled).toBe(false)
  })

  it('allows create optimizations to be explicitly enabled', () => {
    for (const name of names) process.env[name] = 'true'
    jest.resetModules()
    const config = require('./configuration').configuration

    expect(config.boxCreationQuota.redisEnabled).toBe(true)
    expect(config.boxCreationSpeculativeCreate.enabled).toBe(true)
    expect(config.runnerDirectCreate.enabled).toBe(true)
  })

  it('retains explicit false as an emergency fallback', () => {
    for (const name of names) process.env[name] = 'false'
    jest.resetModules()
    const config = require('./configuration').configuration

    expect(config.boxCreationQuota.redisEnabled).toBe(false)
    expect(config.boxCreationSpeculativeCreate.enabled).toBe(false)
    expect(config.runnerDirectCreate.enabled).toBe(false)
  })
})
