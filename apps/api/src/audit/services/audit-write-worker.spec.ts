import { EventEmitter } from 'node:events'
import { Worker } from 'node:worker_threads'
import { AuditLog } from '../entities/audit-log.entity'
import { TypedConfigService } from '../../config/typed-config.service'
import { AuditWriteWorker } from './audit-write-worker'

jest.mock('node:worker_threads', () => ({ Worker: jest.fn() }))

class MockWorker extends EventEmitter {
  postMessage = jest.fn()
  terminate = jest.fn().mockResolvedValue(0)
}

function config(): TypedConfigService {
  return {
    get: (key: string) =>
      ['audit.asyncWritesEnabled', 'audit.writeBatchingEnabled', 'audit.consumerThreadEnabled'].includes(key),
  } as unknown as TypedConfigService
}

function audit(id = '00000000-0000-4000-8000-000000000001'): AuditLog {
  return new AuditLog({ id, actorId: 'actor', actorEmail: '', action: 'create' })
}

function setup() {
  const worker = new MockWorker()
  jest.mocked(Worker).mockImplementation(() => worker as never)
  return { worker, writer: new AuditWriteWorker(config()) }
}

describe('AuditWriteWorker', () => {
  afterEach(() => jest.clearAllMocks())

  it('keeps one resident worker across commands and terminates only at shutdown', async () => {
    const { worker, writer } = setup()
    const inserted = writer.insert(audit())
    const completed = writer.completeHandler('00000000-0000-4000-8000-000000000001', { statusCode: 201 })

    await Promise.resolve()
    expect(Worker).toHaveBeenCalledTimes(1)
    expect(worker.postMessage).toHaveBeenCalledTimes(1)
    const frame = worker.postMessage.mock.calls[0][0]
    expect(frame.commands).toHaveLength(2)
    for (const command of frame.commands) {
      worker.emit('message', { kind: 'result', requestId: command.requestId, auditId: command.id })
    }
    await Promise.all([inserted, completed])
    expect(worker.terminate).not.toHaveBeenCalled()

    const shutdown = writer.onApplicationShutdown()
    expect(worker.postMessage).toHaveBeenCalledWith({ kind: 'shutdown' })
    worker.emit('message', { kind: 'shutdown' })
    await shutdown
    expect(Worker).toHaveBeenCalledTimes(1)
    expect(worker.terminate).toHaveBeenCalledTimes(1)
  })

  it('rejects affected commands when the resident worker fails', async () => {
    const { worker, writer } = setup()
    const inserted = writer.insert(audit())
    const rejection = expect(inserted).rejects.toThrow('worker crashed')

    worker.emit('error', new Error('worker crashed'))
    await rejection
    await writer.onApplicationShutdown()
  })

  it('bounds undelivered commands but still submits a completion for a pending INSERT', async () => {
    const { worker, writer } = setup()
    const writes = []
    for (let i = 0; i < 2112; i++) {
      writes.push(writer.insert(audit(`00000000-0000-4000-8000-${String(i + 100).padStart(12, '0')}`)))
    }
    await expect(writer.insert(audit('00000000-0000-4000-8000-000000009999'))).rejects.toThrow('queue full')

    const completed = writer.completeHandler('00000000-0000-4000-8000-000000000100', { statusCode: 201 })
    await Promise.resolve()
    const messages = worker.postMessage.mock.calls.flatMap(([frame]) => frame.commands ?? [])
    expect(messages.at(-1)).toMatchObject({ commandType: 'complete-handler' })
    for (const message of messages) {
      worker.emit('message', { kind: 'result', requestId: message.requestId, auditId: message.id })
    }
    await Promise.all([...writes, completed])

    const shutdown = writer.onApplicationShutdown()
    worker.emit('message', { kind: 'shutdown' })
    await shutdown
  })

  it('fails pending commands when the worker exits unexpectedly', async () => {
    const { worker, writer } = setup()
    const rejection = expect(writer.insert(audit())).rejects.toThrow('Audit worker exited unexpectedly')
    await Promise.resolve()
    worker.emit('exit')
    await rejection
    expect(worker.terminate).toHaveBeenCalledTimes(1)
    await writer.onApplicationShutdown()
  })

  it('ignores repeated failure notifications', async () => {
    const { worker, writer } = setup()
    const first = expect(writer.insert(audit())).rejects.toThrow('worker crashed')
    await Promise.resolve()
    worker.emit('error', new Error('worker crashed'))
    worker.emit('error', new Error('worker crashed twice'))
    await first
    expect(worker.terminate).toHaveBeenCalledTimes(1)
    await writer.onApplicationShutdown()
  })

  it('rejects new commands once the worker has failed', async () => {
    const { worker, writer } = setup()
    const first = expect(writer.insert(audit())).rejects.toThrow('worker crashed')
    await Promise.resolve()
    worker.emit('error', new Error('worker crashed'))
    await first
    await expect(writer.insert(audit('00000000-0000-4000-8000-000000000002'))).rejects.toThrow(
      'Audit worker is unavailable',
    )
    await writer.onApplicationShutdown()
  })

  it('rejects queued commands when posting to the worker throws', async () => {
    const { worker, writer } = setup()
    worker.postMessage.mockImplementationOnce(() => {
      throw new Error('serialize boom')
    })
    await expect(writer.insert(audit())).rejects.toThrow('serialize boom')

    worker.postMessage.mockImplementationOnce(() => {
      throw new Error('serialize boom again')
    })
    await expect(writer.insert(audit('00000000-0000-4000-8000-000000000002'))).rejects.toThrow('serialize boom again')
    const shutdown = writer.onApplicationShutdown()
    worker.emit('message', { kind: 'shutdown' })
    await shutdown
  })

  it('ignores results that do not match an outstanding request', async () => {
    const { worker, writer } = setup()
    worker.emit('message', { kind: 'result', requestId: 'unknown', auditId: 'whatever' })
    worker.emit('message', {
      kind: 'telemetry',
      event: { type: 'flush', size: 2, latencyMs: 3 },
    })
    worker.emit('message', {
      kind: 'telemetry',
      event: { type: 'dropped', commandType: 'insert', count: 1 },
    })
    worker.emit('message', { kind: 'snapshot', snapshot: { queueDepth: 1, oldestCommandAgeMs: 5 } })

    const inserted = writer.insert(audit())
    await Promise.resolve()
    const frame = worker.postMessage.mock.calls.at(-1)![0]
    for (const command of frame.commands) {
      worker.emit('message', { kind: 'result', requestId: command.requestId, auditId: command.id })
    }
    await inserted
    const shutdown = writer.onApplicationShutdown()
    worker.emit('message', { kind: 'shutdown' })
    await shutdown
  })

  it('returns the same shutdown promise for duplicate shutdown calls', async () => {
    const { worker, writer } = setup()
    const first = writer.onApplicationShutdown()
    expect(writer.onApplicationShutdown()).toBe(first)
    worker.emit('message', { kind: 'shutdown' })
    await first
  })

  it('rejects pending commands when shutdown is not acknowledged in time', async () => {
    jest.useFakeTimers()
    try {
      const { worker, writer } = setup()
      const pending = writer.insert(audit())
      await Promise.resolve()
      const shutdown = writer.onApplicationShutdown()
      const rejection = expect(pending).rejects.toThrow('Audit worker shutdown ended with pending commands')

      await jest.advanceTimersByTimeAsync(5000)
      await Promise.all([rejection, shutdown])
      expect(worker.terminate).toHaveBeenCalledTimes(1)
    } finally {
      jest.useRealTimers()
    }
  })
})
