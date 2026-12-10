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
  const workers: MockWorker[] = []
  jest.mocked(Worker).mockImplementation(() => {
    const instance = new MockWorker()
    workers.push(instance)
    return instance as never
  })
  const writer = new AuditWriteWorker(config())
  return { workers, worker: workers[0]!, writer }
}

function configWith(values: Record<string, boolean>): TypedConfigService {
  return { get: (key: string) => values[key] } as unknown as TypedConfigService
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

  it('respawns the worker with capped backoff and keeps serving after a crash', async () => {
    // queueMicrotask stays real so dispatches flush without timer advancement.
    jest.useFakeTimers({ doNotFake: ['queueMicrotask', 'nextTick'] })
    try {
      const { workers, writer } = setup()
      const first = expect(writer.insert(audit('00000000-0000-4000-8000-000000000001'))).rejects.toThrow(
        'worker crashed',
      )
      await Promise.resolve()
      workers[0]!.emit('error', new Error('worker crashed'))
      await first

      await jest.advanceTimersByTimeAsync(1000)
      expect(Worker).toHaveBeenCalledTimes(2)
      const inserted = writer.insert(audit('00000000-0000-4000-8000-000000000002'))
      await Promise.resolve()
      const frame = workers[1]!.postMessage.mock.calls.at(-1)![0]
      for (const command of frame.commands) {
        workers[1]!.emit('message', { kind: 'result', requestId: command.requestId, auditId: command.id })
      }
      await inserted

      // A result proves the worker is healthy again, so the backoff restarts.
      const second = expect(writer.insert(audit('00000000-0000-4000-8000-000000000003'))).rejects.toThrow(
        'crashed again',
      )
      await Promise.resolve()
      workers[1]!.emit('error', new Error('crashed again'))
      await second
      await jest.advanceTimersByTimeAsync(1000)
      expect(Worker).toHaveBeenCalledTimes(3)

      const shutdown = writer.onApplicationShutdown()
      workers[2]!.emit('message', { kind: 'shutdown' })
      await shutdown
      expect(Worker).toHaveBeenCalledTimes(3)
    } finally {
      jest.useRealTimers()
    }
  })

  it('ignores a terminated predecessor whose exit arrives after a respawn', async () => {
    jest.useFakeTimers({ doNotFake: ['queueMicrotask', 'nextTick'] })
    try {
      const { workers, writer } = setup()
      const first = expect(writer.insert(audit('00000000-0000-4000-8000-000000000001'))).rejects.toThrow(
        'worker crashed',
      )
      await Promise.resolve()
      workers[0]!.emit('error', new Error('worker crashed'))
      await first
      await jest.advanceTimersByTimeAsync(1000)
      expect(Worker).toHaveBeenCalledTimes(2)

      // terminate() is asynchronous; the crashed thread's exit can arrive after
      // the replacement spawned and must not fail it.
      workers[0]!.emit('exit')
      const inserted = writer.insert(audit('00000000-0000-4000-8000-000000000002'))
      await Promise.resolve()
      const frame = workers[1]!.postMessage.mock.calls.at(-1)![0]
      for (const command of frame.commands) {
        workers[1]!.emit('message', { kind: 'result', requestId: command.requestId, auditId: command.id })
      }
      await inserted

      const shutdown = writer.onApplicationShutdown()
      workers[1]!.emit('message', { kind: 'shutdown' })
      await shutdown
      expect(Worker).toHaveBeenCalledTimes(2)
    } finally {
      jest.useRealTimers()
    }
  })

  it('keeps the backoff going when a spawn attempt throws', async () => {
    jest.useFakeTimers({ doNotFake: ['queueMicrotask', 'nextTick'] })
    try {
      const { workers, writer } = setup()
      const first = expect(writer.insert(audit('00000000-0000-4000-8000-000000000001'))).rejects.toThrow(
        'worker crashed',
      )
      await Promise.resolve()
      workers[0]!.emit('error', new Error('worker crashed'))
      await first

      jest.mocked(Worker).mockImplementationOnce(() => {
        throw new Error('EMFILE: too many open files')
      })
      await jest.advanceTimersByTimeAsync(1000)
      expect(Worker).toHaveBeenCalledTimes(2)
      await expect(writer.insert(audit('00000000-0000-4000-8000-000000000002'))).rejects.toThrow(
        'Audit worker is unavailable',
      )

      await jest.advanceTimersByTimeAsync(2000)
      expect(Worker).toHaveBeenCalledTimes(3)
      const inserted = writer.insert(audit('00000000-0000-4000-8000-000000000003'))
      await Promise.resolve()
      const frame = workers[1]!.postMessage.mock.calls.at(-1)![0]
      for (const command of frame.commands) {
        workers[1]!.emit('message', { kind: 'result', requestId: command.requestId, auditId: command.id })
      }
      await inserted

      const shutdown = writer.onApplicationShutdown()
      workers[1]!.emit('message', { kind: 'shutdown' })
      await shutdown
    } finally {
      jest.useRealTimers()
    }
  })

  it('fast-fails completions whose INSERT never crossed IPC', async () => {
    const { worker, writer } = setup()
    const writes = []
    for (let i = 0; i < 2112; i++) {
      writes.push(writer.insert(audit(`00000000-0000-4000-8000-${String(i + 100).padStart(12, '0')}`)))
    }
    const dropped = expect(writer.insert(audit('00000000-0000-4000-8000-000000009999'))).rejects.toThrow('queue full')
    await Promise.resolve()
    await dropped
    // Settle one in-flight insert so the completion below no longer trips the
    // MAX_OUTSTANDING gate — otherwise the queue-full fallback would reject it
    // even without the latch, and the test would prove nothing.
    const frame = worker.postMessage.mock.calls.at(-1)![0]
    const settled = (frame as { commands: { requestId: string; id: string }[] }).commands[0]!
    worker.emit('message', { kind: 'result', requestId: settled.requestId, auditId: settled.id })
    await writes[0]
    const framesBefore = worker.postMessage.mock.calls.length

    await expect(writer.completeHandler('00000000-0000-4000-8000-000000009999', { statusCode: 201 })).rejects.toThrow(
      'queue full',
    )
    expect(worker.postMessage.mock.calls.length).toBe(framesBefore)

    for (const call of worker.postMessage.mock.calls) {
      for (const command of (call[0] as { commands: { requestId: string; id: string }[] }).commands ?? []) {
        worker.emit('message', { kind: 'result', requestId: command.requestId, auditId: command.id })
      }
    }
    await Promise.all(writes)
    const shutdown = writer.onApplicationShutdown()
    worker.emit('message', { kind: 'shutdown' })
    await shutdown
  })

  it('latches inserts dropped on an unavailable worker so their completions fail fast after recovery', async () => {
    jest.useFakeTimers({ doNotFake: ['queueMicrotask', 'nextTick'] })
    try {
      const { workers, writer } = setup()
      const rejection = expect(writer.insert(audit('00000000-0000-4000-8000-000000000004'))).rejects.toThrow(
        'worker crashed',
      )
      await Promise.resolve()
      workers[0]!.emit('error', new Error('worker crashed'))
      await rejection

      await jest.advanceTimersByTimeAsync(1000)
      // The latch stores the rejection the insert actually saw.
      await expect(writer.completeHandler('00000000-0000-4000-8000-000000000004', { statusCode: 201 })).rejects.toThrow(
        'worker crashed',
      )
      // The latch settled the completion without crossing IPC to the respawned worker.
      expect(workers[1]!.postMessage).not.toHaveBeenCalled()
      const shutdown = writer.onApplicationShutdown()
      workers[1]!.emit('message', { kind: 'shutdown' })
      await shutdown
    } finally {
      jest.useRealTimers()
    }
  })

  it('spawns no worker when the process skips connections', async () => {
    const writer = new AuditWriteWorker(
      configWith({
        'audit.asyncWritesEnabled': true,
        'audit.writeBatchingEnabled': true,
        'audit.consumerThreadEnabled': true,
        skipConnections: true,
      }),
    )
    await expect(writer.insert(audit())).rejects.toThrow('Audit worker is unavailable')
    expect(Worker).not.toHaveBeenCalled()
    await writer.onApplicationShutdown()
  })

  it('spawns no worker when asynchronous writes are disabled', async () => {
    const writer = new AuditWriteWorker(
      configWith({
        'audit.asyncWritesEnabled': false,
        'audit.writeBatchingEnabled': true,
        'audit.consumerThreadEnabled': true,
      }),
    )
    expect(Worker).not.toHaveBeenCalled()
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

  it('finishes shutdown promptly when the worker fails during it', async () => {
    jest.useFakeTimers()
    try {
      const { worker, writer } = setup()
      const pending = writer.insert(audit())
      await Promise.resolve()
      const shutdown = writer.onApplicationShutdown()
      const rejection = expect(pending).rejects.toThrow('worker crashed')

      worker.emit('error', new Error('worker crashed'))
      await Promise.all([rejection, shutdown])
      expect(worker.terminate).toHaveBeenCalledTimes(1)
    } finally {
      jest.useRealTimers()
    }
  })
})
