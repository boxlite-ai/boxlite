describe('database connection acquisition budget', () => {
  const original = process.env.DB_POOL_CONNECTION_TIMEOUT_MS
  afterEach(() => {
    if (original === undefined) delete process.env.DB_POOL_CONNECTION_TIMEOUT_MS
    else process.env.DB_POOL_CONNECTION_TIMEOUT_MS = original
    jest.resetModules()
  })

  function timeout(value?: string): number {
    if (value === undefined) delete process.env.DB_POOL_CONNECTION_TIMEOUT_MS
    else process.env.DB_POOL_CONNECTION_TIMEOUT_MS = value
    jest.resetModules()
    return require('./configuration').configuration.database.pool.connectionTimeoutMillis
  }

  it('defaults to a finite five-second acquisition timeout', () => {
    expect(timeout()).toBe(5000)
  })

  it('honors a positive configured timeout', () => {
    expect(timeout('250')).toBe(250)
  })

  it.each(['0', '-1', '1.5', '100ms', 'Infinity', '2147483648'])('rejects invalid timeout %s', (value) => {
    expect(() => timeout(value)).toThrow('DB_POOL_CONNECTION_TIMEOUT_MS')
  })
})

describe('instance-wide pool budget under cluster', () => {
  const names = ['DB_POOL_MAX', 'DB_POOL_MIN', 'WORKER_COUNT']
  const original = Object.fromEntries(names.map((name) => [name, process.env[name]]))

  afterEach(() => {
    for (const name of names) {
      if (original[name] === undefined) delete process.env[name]
      else process.env[name] = original[name]
    }
    jest.resetModules()
  })

  function pool(env: Record<string, string | undefined>): { max: number | undefined; min: number | undefined } {
    for (const name of names) {
      if (env[name] === undefined) delete process.env[name]
      else process.env[name] = env[name]
    }
    jest.resetModules()
    return require('./configuration').configuration.database.pool
  }

  it('leaves a single process exactly as before', () => {
    expect(pool({})).toMatchObject({ max: undefined, min: undefined })
    expect(pool({ DB_POOL_MAX: '50', DB_POOL_MIN: '4' })).toMatchObject({ max: 50, min: 4 })
    expect(pool({ WORKER_COUNT: '1', DB_POOL_MAX: '50' })).toMatchObject({ max: 50 })
  })

  it('divides the configured max by a fixed four, rounding up (throwaway)', () => {
    expect(pool({ WORKER_COUNT: '2', DB_POOL_MAX: '50', DB_POOL_MIN: '4' })).toMatchObject({ max: 13, min: 2 })
    expect(pool({ WORKER_COUNT: '4', DB_POOL_MAX: '50', DB_POOL_MIN: '1' })).toMatchObject({ max: 13, min: 0 })
  })

  it('divides the node-postgres default of ten by four when nothing is configured (throwaway)', () => {
    expect(pool({ WORKER_COUNT: '2' })).toMatchObject({ max: 3, min: undefined })
    expect(pool({ WORKER_COUNT: '4' })).toMatchObject({ max: 3 })
  })

  it('never hands a worker less than one connection', () => {
    expect(pool({ WORKER_COUNT: '8', DB_POOL_MAX: '3' })).toMatchObject({ max: 1 })
  })

  it('treats a malformed worker count as a single process', () => {
    expect(pool({ WORKER_COUNT: 'abc', DB_POOL_MAX: '50' })).toMatchObject({ max: 50 })
    expect(pool({ WORKER_COUNT: '0', DB_POOL_MAX: '50' })).toMatchObject({ max: 50 })
  })
})
