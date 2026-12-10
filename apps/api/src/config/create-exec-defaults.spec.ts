describe('speculative create optimization defaults', () => {
  const names = [
    'BOX_CREATION_QUOTA_REDIS_ENABLED',
    'BOX_CREATION_SPECULATIVE_CREATE_ENABLED',
    'BOX_CREATION_SPECULATIVE_INFLIGHT_LIMIT',
    'API_KEY_VALIDATION_CACHE_TTL_SECONDS',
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

  it('defaults speculative create and the Redis quota on with a bounded in-flight default', () => {
    const config = read()

    expect(config.boxCreationQuota.redisEnabled).toBe(true)
    expect(config.boxCreationSpeculativeCreate.enabled).toBe(true)
    expect(config.boxCreationSpeculativeCreate.inflightLimit).toBe(100)
    expect(config.apiKey.validationCacheTtlSeconds).toBe(10_800)
    expect(config.runnerDirectCreate.enabled).toBe(true)
  })

  it('allows the optimization and its resource bound to be explicitly enabled', () => {
    process.env.BOX_CREATION_QUOTA_REDIS_ENABLED = 'true'
    process.env.BOX_CREATION_SPECULATIVE_CREATE_ENABLED = 'true'
    process.env.BOX_CREATION_SPECULATIVE_INFLIGHT_LIMIT = '25'
    jest.resetModules()
    const config = require('./configuration').configuration

    expect(config.boxCreationQuota.redisEnabled).toBe(true)
    expect(config.boxCreationSpeculativeCreate.enabled).toBe(true)
    expect(config.boxCreationSpeculativeCreate.inflightLimit).toBe(25)
  })

  it('retains explicit false as an emergency fallback', () => {
    process.env.BOX_CREATION_QUOTA_REDIS_ENABLED = 'false'
    process.env.BOX_CREATION_SPECULATIVE_CREATE_ENABLED = 'false'
    process.env.RUNNER_DIRECT_CREATE_ENABLED = 'false'
    jest.resetModules()
    const config = require('./configuration').configuration

    expect(config.boxCreationQuota.redisEnabled).toBe(false)
    expect(config.boxCreationSpeculativeCreate.enabled).toBe(false)
    expect(config.runnerDirectCreate.enabled).toBe(false)
  })
})
