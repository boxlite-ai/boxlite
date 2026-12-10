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

describe('database pool sizing', () => {
  const names = ['DB_POOL_MAX', 'DB_POOL_MIN', 'DB_POOL_IDLE_TIMEOUT_MS', 'DB_POOL_AGGRESSIVE_WARMUP_ENABLED'] as const
  const original = Object.fromEntries(names.map((name) => [name, process.env[name]]))
  afterEach(() => {
    for (const name of names) {
      if (original[name] === undefined) delete process.env[name]
      else process.env[name] = original[name]
    }
    jest.resetModules()
  })

  function pool(values: Record<string, string | undefined>): {
    max: number
    min: number
    idleTimeoutMillis: number
    warmup: { enabled: boolean }
  } {
    for (const name of names) {
      const value = values[name]
      if (value === undefined) delete process.env[name]
      else process.env[name] = value
    }
    jest.resetModules()
    return require('./configuration').configuration.database.pool
  }

  it('holds the pool at the ceiling by default: no floor, pg-default ceiling', () => {
    expect(pool({})).toMatchObject({ max: 10, min: 10, idleTimeoutMillis: 30_000, warmup: { enabled: true } })
  })

  it('stays conservative when the aggressive warmup is disabled: no floor, pg-default ceiling', () => {
    expect(pool({ DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({
      max: 10,
      min: 0,
      idleTimeoutMillis: 30_000,
      warmup: { enabled: false },
    })
  })

  it('raises the ceiling to hold an explicitly configured floor', () => {
    expect(pool({ DB_POOL_MIN: '20' })).toMatchObject({ max: 20, min: 20, idleTimeoutMillis: 30_000 })
  })

  it('keeps the pg-default ceiling for a partial floor while the warmup is disabled', () => {
    expect(pool({ DB_POOL_MIN: '5', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({
      max: 10,
      min: 5,
      idleTimeoutMillis: 30_000,
    })
  })

  it('clamps the floor to an explicitly lower ceiling', () => {
    expect(pool({ DB_POOL_MAX: '10', DB_POOL_MIN: '30' })).toMatchObject({
      max: 10,
      min: 10,
      idleTimeoutMillis: 30_000,
    })
  })

  it('honors a zero floor and a zero idle timeout while the warmup is disabled', () => {
    expect(
      pool({ DB_POOL_MIN: '0', DB_POOL_IDLE_TIMEOUT_MS: '0', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' }),
    ).toMatchObject({
      max: 10,
      min: 0,
      idleTimeoutMillis: 0,
    })
  })

  it('keeps only the configured floor while the aggressive warmup is off', () => {
    expect(pool({ DB_POOL_MAX: '25', DB_POOL_MIN: '20', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({
      max: 25,
      min: 20,
      warmup: { enabled: false },
    })
  })

  it.each(['', 'TRUE', '1', 'yes'])('reads the aggressive warmup switch strictly: %s enables it', (value) => {
    expect(pool({ DB_POOL_AGGRESSIVE_WARMUP_ENABLED: value }).warmup.enabled).toBe(true)
  })

  it('reads the aggressive warmup switch strictly: false disables it', () => {
    expect(pool({ DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' }).warmup.enabled).toBe(false)
  })

  it('raises the floor to the ceiling under the aggressive warmup', () => {
    expect(pool({ DB_POOL_MAX: '25', DB_POOL_MIN: '20', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'true' })).toMatchObject({
      max: 25,
      min: 25,
      warmup: { enabled: true },
    })
  })

  it.each([
    [{}, 10],
    [{ DB_POOL_MIN: '30' }, 30],
  ])('holds the resolved ceiling when the warmup has no explicit one: %p', (values, ceiling) => {
    expect(pool({ ...values, DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'true' })).toMatchObject({
      max: ceiling,
      min: ceiling,
    })
  })

  it.each([
    ['DB_POOL_MAX', 'abc'],
    ['DB_POOL_MAX', '-1'],
    ['DB_POOL_MAX', '0'],
    ['DB_POOL_MIN', '2.5'],
    ['DB_POOL_MIN', 'thirty'],
    ['DB_POOL_IDLE_TIMEOUT_MS', 'Infinity'],
    ['DB_POOL_IDLE_TIMEOUT_MS', '2147483648'],
  ])('rejects malformed %s=%s at boot', (name, value) => {
    expect(() => pool({ [name]: value })).toThrow(name)
  })
})

describe('per-instance pool budget under cluster', () => {
  const names = ['DB_POOL_MAX', 'DB_POOL_MIN', 'DB_POOL_AGGRESSIVE_WARMUP_ENABLED', 'WORKER_COUNT'] as const
  const original = Object.fromEntries(names.map((name) => [name, process.env[name]]))

  afterEach(() => {
    for (const name of names) {
      if (original[name] === undefined) delete process.env[name]
      else process.env[name] = original[name]
    }
    jest.resetModules()
  })

  function pool(values: Record<string, string | undefined>): { max: number; min: number } {
    for (const name of names) {
      const value = values[name]
      if (value === undefined) delete process.env[name]
      else process.env[name] = value
    }
    jest.resetModules()
    return require('./configuration').configuration.database.pool
  }

  it('leaves a single process exactly the budget, and a worker count always arrives from the primary', () => {
    expect(pool({})).toMatchObject({ max: 10, min: 10 })
    expect(pool({ DB_POOL_MAX: '25', DB_POOL_MIN: '20', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({
      max: 25,
      min: 20,
    })
    expect(pool({ WORKER_COUNT: '1', DB_POOL_MAX: '25', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({
      max: 25,
      min: 0,
    })
  })

  it('splits a configured budget across workers by rounding up', () => {
    // 25 across two workers is 13 each: the instance may hold one connection
    // more than its budget, and no worker may hold less than an even share.
    expect(
      pool({ WORKER_COUNT: '2', DB_POOL_MAX: '25', DB_POOL_MIN: '20', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' }),
    ).toMatchObject({ max: 13, min: 10 })
    expect(
      pool({ WORKER_COUNT: '4', DB_POOL_MAX: '25', DB_POOL_MIN: '20', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' }),
    ).toMatchObject({ max: 7, min: 5 })
    expect(
      pool({ WORKER_COUNT: '3', DB_POOL_MAX: '10', DB_POOL_MIN: '0', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' }),
    ).toMatchObject({ max: 4, min: 0 })
  })

  it('splits the unset default budget of ten the same way', () => {
    expect(pool({ WORKER_COUNT: '2', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({ max: 5, min: 0 })
    expect(pool({ WORKER_COUNT: '8', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false' })).toMatchObject({ max: 2, min: 0 })
  })

  it('keeps the aggressive warmup holding the per-worker ceiling', () => {
    expect(pool({ WORKER_COUNT: '2', DB_POOL_MAX: '25', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'true' })).toMatchObject({
      max: 13,
      min: 13,
      warmup: { enabled: true },
    })
  })

  it('treats an unreadable worker count as a single process', () => {
    expect(pool({ WORKER_COUNT: 'abc', DB_POOL_MAX: '25' })).toMatchObject({ max: 25 })
    expect(pool({ WORKER_COUNT: '0', DB_POOL_MAX: '25' })).toMatchObject({ max: 25 })
  })

  it('still refuses a malformed budget at boot, whatever the worker count', () => {
    expect(() => pool({ WORKER_COUNT: '2', DB_POOL_MAX: 'abc' })).toThrow('DB_POOL_MAX')
    expect(() => pool({ WORKER_COUNT: '2', DB_POOL_MAX: '0' })).toThrow('DB_POOL_MAX')
    expect(() => pool({ WORKER_COUNT: '2', DB_POOL_MIN: '2.5' })).toThrow('DB_POOL_MIN')
  })

  it('gates the cluster worker count by the same budget the pool splits', () => {
    const { instancePoolBudget } = require('./pool-budget')
    expect(instancePoolBudget({ DB_POOL_MAX: '25' })).toBe(25)
    expect(instancePoolBudget({})).toBe(10)
    expect(instancePoolBudget({ DB_POOL_MIN: '30' })).toBe(30)
    expect(instancePoolBudget({ DB_POOL_MAX: 'abc' })).toBe(10)
  })
})
