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
  const names = [
    'DB_POOL_MAX',
    'DB_POOL_MIN',
    'DB_POOL_IDLE_TIMEOUT_MS',
    'DB_POOL_AGGRESSIVE_WARMUP_ENABLED',
    'DB_POOL_WARMUP_IDLE_PING_MS',
  ] as const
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
    warmup: { enabled: boolean; idlePingMillis: number }
  } {
    for (const name of names) {
      const value = values[name]
      if (value === undefined) delete process.env[name]
      else process.env[name] = value
    }
    jest.resetModules()
    return require('./configuration').configuration.database.pool
  }

  it('retains the default floor of 20 and lifts the ceiling to hold it', () => {
    expect(pool({})).toMatchObject({ max: 20, min: 20, idleTimeoutMillis: 30_000 })
  })

  it('raises the ceiling to hold an explicitly configured floor', () => {
    expect(pool({ DB_POOL_MIN: '20' })).toMatchObject({ max: 20, min: 20, idleTimeoutMillis: 30_000 })
  })

  it('keeps the pg-default ceiling for a partial floor', () => {
    expect(pool({ DB_POOL_MIN: '5' })).toMatchObject({ max: 10, min: 5, idleTimeoutMillis: 30_000 })
  })

  it('clamps the floor to an explicitly lower ceiling', () => {
    expect(pool({ DB_POOL_MAX: '10', DB_POOL_MIN: '30' })).toMatchObject({
      max: 10,
      min: 10,
      idleTimeoutMillis: 30_000,
    })
  })

  it('honors a zero floor and a zero idle timeout', () => {
    expect(pool({ DB_POOL_MIN: '0', DB_POOL_IDLE_TIMEOUT_MS: '0' })).toMatchObject({
      max: 10,
      min: 0,
      idleTimeoutMillis: 0,
    })
  })

  it('keeps only the configured floor while the aggressive warmup is off', () => {
    expect(pool({ DB_POOL_MAX: '25', DB_POOL_MIN: '20' })).toMatchObject({
      max: 25,
      min: 20,
      warmup: { enabled: false, idlePingMillis: 120_000 },
    })
  })

  it.each(['', 'false', 'TRUE', '1', 'yes'])(
    'reads the aggressive warmup switch strictly: %s leaves it off',
    (value) => {
      expect(pool({ DB_POOL_AGGRESSIVE_WARMUP_ENABLED: value }).warmup.enabled).toBe(false)
    },
  )

  it('raises the floor to the ceiling under the aggressive warmup', () => {
    expect(pool({ DB_POOL_MAX: '25', DB_POOL_MIN: '20', DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'true' })).toMatchObject({
      max: 25,
      min: 25,
      warmup: { enabled: true, idlePingMillis: 120_000 },
    })
  })

  it.each([
    [{}, 20],
    [{ DB_POOL_MIN: '0' }, 10],
    [{ DB_POOL_MIN: '30' }, 30],
  ])('holds the resolved ceiling when the warmup has no explicit one: %p', (values, ceiling) => {
    expect(pool({ ...values, DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'true' })).toMatchObject({
      max: ceiling,
      min: ceiling,
    })
  })

  it('honors a configured idle ping threshold', () => {
    expect(pool({ DB_POOL_WARMUP_IDLE_PING_MS: '300000' }).warmup.idlePingMillis).toBe(300_000)
  })

  it.each([
    ['DB_POOL_MAX', 'abc'],
    ['DB_POOL_MAX', '-1'],
    ['DB_POOL_MAX', '0'],
    ['DB_POOL_MIN', '2.5'],
    ['DB_POOL_MIN', 'thirty'],
    ['DB_POOL_IDLE_TIMEOUT_MS', 'Infinity'],
    ['DB_POOL_IDLE_TIMEOUT_MS', '2147483648'],
    ['DB_POOL_WARMUP_IDLE_PING_MS', '999'],
    ['DB_POOL_WARMUP_IDLE_PING_MS', '2m'],
  ])('rejects malformed %s=%s at boot', (name, value) => {
    expect(() => pool({ [name]: value })).toThrow(name)
  })
})
