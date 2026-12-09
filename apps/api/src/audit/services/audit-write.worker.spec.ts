import { EventEmitter } from 'node:events'

type FakePort = EventEmitter & { postMessage: jest.Mock; close: jest.Mock }

const port = new EventEmitter() as unknown as FakePort
port.postMessage = jest.fn()
port.close = jest.fn()
let activePort: FakePort | null = port

const mockDatabase: Record<string, unknown> = {}
const mockClient = Object.assign(new EventEmitter(), {
  query: jest.fn(),
  end: jest.fn().mockResolvedValue(undefined),
  release: jest.fn(),
  connection: { stream: { destroy: jest.fn() } },
})
const mockPool = Object.assign(new EventEmitter(), {
  connect: jest.fn().mockResolvedValue(mockClient),
  end: jest.fn().mockResolvedValue(undefined),
})

jest.mock('node:worker_threads', () => ({
  get parentPort() {
    return activePort
  },
  get workerData() {
    return { database: mockDatabase }
  },
}))
const mockPoolCalls: unknown[][] = []
jest.mock('pg', () => ({
  // A regular function so `new Pool(...)` accepts the returned object override.
  Pool: function (...args: unknown[]) {
    mockPoolCalls.push(args)
    return mockPool
  },
}))

function audit(id: string) {
  return { id, actorId: 'actor', actorEmail: 'actor@example.test', action: 'box.create', createdAt: new Date(0) }
}

function defaultDatabase(): Record<string, unknown> {
  return {
    host: 'db.internal',
    port: 5432,
    username: 'audit',
    password: 'secret',
    database: 'application_ctx',
    schema: '',
    tls: { enabled: false, rejectUnauthorized: false },
    pool: { connectionTimeoutMillis: 1000, idleTimeoutMillis: 1000 },
  }
}

function importWorker(overrides: Record<string, unknown> = {}): unknown {
  Object.assign(mockDatabase, defaultDatabase(), overrides)
  jest.resetModules()
  mockPool.connect.mockResolvedValue(mockClient)
  mockClient.query.mockResolvedValue({ rows: [], rowCount: 0 })
  let thrown: unknown
  jest.isolateModules(() => {
    try {
      require('./audit-write.worker')
    } catch (error) {
      thrown = error
    }
  })
  return thrown
}

async function until(condition: () => boolean, tries = 100): Promise<void> {
  for (let i = 0; i < tries && !condition(); i++) await new Promise((resolve) => setTimeout(resolve, 5))
  expect(condition()).toBe(true)
}

function posted(kind: string) {
  return port.postMessage.mock.calls.map(([message]) => message).filter((message) => message.kind === kind)
}

function send(message: Record<string, unknown>): void {
  port.emit('message', message)
}

async function awaitShutdown(): Promise<void> {
  send({ kind: 'shutdown' })
  await until(() => port.close.mock.calls.length > 0, 1400)
}

beforeEach(() => {
  activePort = port
  port.removeAllListeners()
  mockPool.removeAllListeners('error')
  mockClient.removeAllListeners('error')
  port.postMessage.mockClear()
  port.close.mockClear()
  mockPool.connect.mockClear()
  mockPool.end.mockClear()
  mockClient.query.mockReset()
  mockClient.release.mockClear()
  mockClient.connection.stream.destroy.mockClear()
})

afterEach(() => {
  activePort = null
})

describe('audit write worker entry', () => {
  it('refuses to start outside a worker thread', () => {
    activePort = null
    const thrown = importWorker()
    expect(thrown).toBeInstanceOf(Error)
    expect((thrown as Error).message).toBe('Audit writer must run inside a worker thread')
    expect(mockPoolCalls).toHaveLength(0)
  })

  it('rejects a malformed database schema before creating the pool', () => {
    const thrown = importWorker({ schema: 'bad schema name' })
    expect(thrown).toBeInstanceOf(Error)
    expect((thrown as Error).message).toBe('Invalid audit worker schema')
    expect(mockPoolCalls).toHaveLength(0)
  })

  it('builds a single-connection pool from the handed database settings', async () => {
    importWorker({ schema: 'audit_tenant', tls: { enabled: true, rejectUnauthorized: false } })

    expect(mockPoolCalls).toHaveLength(1)
    expect(mockPoolCalls[0][0]).toMatchObject({
      host: 'db.internal',
      port: 5432,
      user: 'audit',
      password: 'secret',
      database: 'application_ctx',
      ssl: { rejectUnauthorized: false },
      max: 1,
      connectionTimeoutMillis: 1000,
      idleTimeoutMillis: 1000,
      application_name: 'boxlite-audit-worker:audit_tenant',
      options: '-c search_path=audit_tenant,public',
    })
    await awaitShutdown()
  })

  it('truncates the stamped application name to the PostgreSQL identifier limit', async () => {
    importWorker({ schema: 'a'.repeat(80) })

    const options = mockPoolCalls.at(-1)![0] as { application_name: string }
    expect(options.application_name).toHaveLength(63)
    expect(options.application_name.startsWith('boxlite-audit-worker:')).toBe(true)
    await awaitShutdown()
  })

  it('caps the pool connection timeout at the audit write deadline', async () => {
    importWorker({ pool: { connectionTimeoutMillis: 60_000, idleTimeoutMillis: 1000 } })
    expect(mockPoolCalls.at(-1)![0]).toMatchObject({ connectionTimeoutMillis: 5000 })

    // pg reads 0 as "no timeout"; the deadline must still apply.
    importWorker({ pool: { connectionTimeoutMillis: 0, idleTimeoutMillis: 1000 } })
    expect(mockPoolCalls.at(-1)![0]).toMatchObject({ connectionTimeoutMillis: 5000 })
    await awaitShutdown()
  })

  it('answers metrics with the batcher snapshot', async () => {
    importWorker()
    send({ kind: 'metrics' })
    await until(() => posted('snapshot').length > 0)

    expect(posted('snapshot')[0]).toEqual({ kind: 'snapshot', snapshot: { queueDepth: 0, oldestCommandAgeMs: 0 } })
    await awaitShutdown()
  })

  it('persists an INSERT command and reports a result without error', async () => {
    importWorker()
    send({ kind: 'commands', commands: [{ requestId: 'r1', commandType: 'insert', id: 'id-1', log: audit('id-1') }] })
    await until(() => posted('result').length > 0)

    const insertCalls = mockClient.query.mock.calls.filter(([sql]) => String(sql).includes('INSERT INTO audit_log'))
    expect(insertCalls).toHaveLength(1)
    expect(insertCalls[0][1]).toEqual(expect.arrayContaining(['id-1']))
    expect(posted('result')[0]).toMatchObject({ kind: 'result', requestId: 'r1', auditId: 'id-1' })
    expect(posted('result')[0].error).toBeUndefined()
    expect(posted('telemetry').some((message) => message.event?.type === 'flush')).toBe(true)
    await awaitShutdown()
  })

  it('folds a completion into a queued INSERT and resolves both requests', async () => {
    importWorker()
    send({
      kind: 'commands',
      commands: [
        { requestId: 'r1', commandType: 'insert', id: 'id-2', log: audit('id-2') },
        { requestId: 'r2', commandType: 'complete-handler', id: 'id-2', update: { statusCode: 201 } },
      ],
    })
    await until(() => posted('result').length >= 2)

    const insertCalls = mockClient.query.mock.calls.filter(([sql]) => String(sql).includes('INSERT INTO audit_log'))
    expect(insertCalls).toHaveLength(1)
    expect(insertCalls[0][1]).toEqual(expect.arrayContaining([201]))
    for (const requestId of ['r1', 'r2']) {
      const message = posted('result').find((item) => item.requestId === requestId)
      expect(message).toMatchObject({ requestId, auditId: 'id-2' })
      expect(message.error).toBeUndefined()
    }
    expect(posted('telemetry').some((message) => message.event?.type === 'folded')).toBe(true)
    await awaitShutdown()
  })

  it('reports an error result when a completion misses its row', async () => {
    importWorker()
    send({
      kind: 'commands',
      commands: [{ requestId: 'r3', commandType: 'complete-response', id: 'id-3', update: { statusCode: 200 } }],
    })
    await until(() => posted('result').length > 0)

    expect(posted('result')[0]).toMatchObject({ kind: 'result', requestId: 'r3', auditId: 'id-3' })
    expect(posted('result')[0].error).toContain('Pending audit log not found')
    await awaitShutdown()
  })

  it('renews a lease successfully when the row is still pending', async () => {
    importWorker()
    mockClient.query.mockResolvedValue({ rows: [{ id: 'id-4' }], rowCount: 1 })
    send({ kind: 'commands', commands: [{ requestId: 'r4', commandType: 'lease', id: 'id-4', initial: true }] })
    await until(() => posted('result').length > 0)

    expect(posted('result')[0]).toMatchObject({ requestId: 'r4', auditId: 'id-4' })
    expect(posted('result')[0].error).toBeUndefined()
    expect(mockClient.query.mock.calls.some(([sql]) => String(sql).includes('SET "leaseExpiresAt"'))).toBe(true)
    await awaitShutdown()
  })

  it('relays statement failures as error results', async () => {
    importWorker()
    mockClient.query.mockRejectedValue(new Error('audit relation missing'))
    send({ kind: 'commands', commands: [{ requestId: 'r5', commandType: 'insert', id: 'id-5', log: audit('id-5') }] })
    await until(() => posted('result').length > 0)

    expect(posted('result')[0].error).toContain('audit relation missing')
    expect(mockClient.release).toHaveBeenCalled()
    await awaitShutdown()
  })

  it('never reports an empty error string as success', async () => {
    importWorker()
    mockClient.query.mockRejectedValue(new Error(''))
    send({ kind: 'commands', commands: [{ requestId: 'r7', commandType: 'insert', id: 'id-7', log: audit('id-7') }] })
    await until(() => posted('result').length > 0)

    expect(posted('result')[0].error).toBe('Audit write failed')
    await awaitShutdown()
  })

  it('still acknowledges shutdown when ending the pool fails', async () => {
    importWorker()
    mockPool.end.mockRejectedValueOnce(new Error('pool end failed'))
    send({ kind: 'shutdown' })
    await until(() => port.close.mock.calls.length > 0)

    expect(posted('shutdown')).toHaveLength(1)
  })

  it('rejects an unknown command type', async () => {
    importWorker()
    send({ kind: 'command', requestId: 'r6', commandType: 'explode', id: 'id-6' })
    await until(() => posted('result').length > 0)

    expect(posted('result')[0].error).toBe('Unknown audit command: explode')
    await awaitShutdown()
  })

  it('survives an idle pool client error and keeps accepting commands', async () => {
    importWorker()
    expect(() => mockPool.emit('error', new Error('server restarted'))).not.toThrow()

    send({ kind: 'commands', commands: [{ requestId: 'r9', commandType: 'insert', id: 'id-9', log: audit('id-9') }] })
    await until(() => posted('result').length > 0)
    expect(posted('result')[0]).toMatchObject({ requestId: 'r9', auditId: 'id-9' })
    expect(posted('result')[0].error).toBeUndefined()
    await awaitShutdown()
  })

  it('fails an in-flight flush when the checked-out client drops, then keeps serving', async () => {
    importWorker()
    let breakQuery!: () => void
    mockClient.query.mockImplementation(async (sql: unknown) => {
      if (String(sql).includes('INSERT INTO audit_log')) {
        return new Promise((_resolve, reject) => {
          breakQuery = () => reject(new Error('server closed the connection'))
        })
      }
      return { rows: [], rowCount: 0 }
    })
    send({
      kind: 'commands',
      commands: [{ requestId: 'r10', commandType: 'insert', id: 'id-10', log: audit('id-10') }],
    })
    await until(() => mockClient.query.mock.calls.some(([sql]) => String(sql).includes('INSERT INTO audit_log')))

    mockClient.emit('error', new Error('server closed the connection'))
    breakQuery()
    await until(() => posted('result').length > 0)
    expect(posted('result')[0].error).toContain('server closed the connection')
    expect(mockClient.release).toHaveBeenCalledWith(expect.any(Error))

    mockClient.query.mockReset()
    mockClient.query.mockResolvedValue({ rows: [], rowCount: 0 })
    send({
      kind: 'commands',
      commands: [{ requestId: 'r11', commandType: 'insert', id: 'id-11', log: audit('id-11') }],
    })
    await until(() => posted('result').length > 1)
    expect(posted('result')[1]).toMatchObject({ requestId: 'r11', auditId: 'id-11' })
    expect(posted('result')[1].error).toBeUndefined()
    expect(mockClient.release).toHaveBeenLastCalledWith()
    await awaitShutdown()
  }, 15000)

  it('shuts the client down on the flush deadline, then keeps serving', async () => {
    importWorker()
    let breakQuery!: () => void
    mockClient.query.mockImplementation((sql: unknown) => {
      if (String(sql).includes('INSERT INTO audit_log')) {
        return new Promise((_resolve, reject) => {
          breakQuery = () => reject(new Error('client has encountered a connection error'))
        })
      }
      return { rows: [], rowCount: 0 }
    })
    send({
      kind: 'commands',
      commands: [{ requestId: 'r12', commandType: 'insert', id: 'id-12', log: audit('id-12') }],
    })
    await until(() => mockClient.query.mock.calls.some(([sql]) => String(sql).includes('INSERT INTO audit_log')), 200)

    await until(() => posted('result').length > 0, 1400)
    expect(posted('result')[0].error).toContain('deadline')
    expect(mockClient.end).toHaveBeenCalled()
    // Destroying the socket settles the in-flight query, which lets the runner
    // finish its release path (the real pg client behaves the same way).
    breakQuery()
    await new Promise((resolve) => setImmediate(resolve))
    expect(mockClient.release).toHaveBeenCalledWith(expect.any(Error))

    mockClient.query.mockReset()
    mockClient.query.mockResolvedValue({ rows: [], rowCount: 0 })
    send({
      kind: 'commands',
      commands: [{ requestId: 'r13', commandType: 'insert', id: 'id-13', log: audit('id-13') }],
    })
    await until(() => posted('result').length > 1)
    expect(posted('result')[1].error).toBeUndefined()
    // The query mock now resolves, so the drain finishes promptly and the
    // handshake can be awaited like everywhere else.
    await awaitShutdown()
  }, 20000)

  it('ends the pool and closes the port after an acknowledged shutdown', async () => {
    importWorker()
    send({ kind: 'shutdown' })
    await until(() => port.close.mock.calls.length > 0)

    expect(mockPool.end).toHaveBeenCalled()
    expect(posted('shutdown')).toHaveLength(1)
  })
})
