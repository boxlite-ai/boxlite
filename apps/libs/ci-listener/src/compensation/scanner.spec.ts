/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { ExecutionScope } from '../execution/model'
import { GitHubRequestError } from '../github'
import { SqliteStateDatabase } from '../state/sqlite'
import { ListenerState } from '../state/store'
import { GitHubRepositoryScanner, RepositoryCompensation, RepositoryScanSession } from './scanner'
import { RepositoryScanQueue, ScanClaim } from './queue'

const deferred = () => {
  let resolve!: () => void
  const promise = new Promise<void>((done) => {
    resolve = done
  })
  return { promise, resolve }
}
describe('CI independent compensation lanes', () => {
  let directory: string, database: SqliteStateDatabase, state: ListenerState, queue: RepositoryScanQueue
  let stop: AbortController, report: jest.Mock, leases: ScanClaim[]
  beforeEach(async () => {
    directory = mkdtempSync(join(tmpdir(), 'ci-scan-lanes-'))
    database = new SqliteStateDatabase(directory)
    state = new ListenerState(database, 'scans')
    queue = state.scans()
    stop = new AbortController()
    report = jest.fn()
    leases = []
    await state.initialize()
    const main = (await state.acquire('main', 300000))!
    for (let id = 1; id <= 3; id++) {
      const scope: ExecutionScope = {
        binding: 'binding-' + id,
        generation: 1,
        organization: 'tenant',
        actor: 'actor',
        installation: { id, account: { id, login: 'owner', type: 'User' } },
        runners: {
          kind: 'repository',
          repository: { id, owner: { id, login: 'owner' }, name: 'repo', private: true },
          allowPrivate: true,
          allowPublic: false,
        },
      }
      await queue.synchronize(main, 'app', scope.binding, [scope])
    }
  })
  afterEach(async () => {
    stop.abort()
    await database.close()
    rmSync(directory, { recursive: true, force: true })
  })
  const run = (open: (claim: ScanClaim, signal: AbortSignal) => Promise<RepositoryScanSession>) =>
    new RepositoryCompensation({ queue, open, report, wake: jest.fn(), tickMs: 1, intervalMs: 300000 })

  it('confirms only departed jobs and keeps unknown jobs for another scan', async () => {
    const pat = new ListenerState(database, 'pat')
    await pat.initialize()
    const main = (await pat.acquire('scheduler', 300000))!
    const repository = { id: 21, owner: { id: 7, login: 'owner' }, name: 'repo', private: true }
    const scope: ExecutionScope = {
      binding: 'personal-token',
      generation: 1,
      organization: 'tenant',
      actor: 'actor',
      installation: { id: 0, account: { ...repository.owner, type: 'User' } },
      runners: { kind: 'repository', repository, allowPrivate: true, allowPublic: false },
    }
    const scans = pat.scans()
    await scans.synchronize(main, 'personal-token', scope.binding, [scope])
    const jobs = [100, 101, 102, 103, 104].map((job) => ({
      repository: repository.id,
      run: 55,
      job,
      labels: ['boxlite'],
      runner: null,
      status: 'queued' as const,
    }))
    const initial = (await scans.claim('seed-scanner'))!
    await scans.publish(initial, jobs, ['boxlite'])
    await scans.finish(initial, { success: true, intervalMs: 1 })
    await new Promise((done) => setTimeout(done, 5))
    const claim = (await scans.claim('scanner'))!
    const scanner = new GitHubRepositoryScanner({
      queue: scans,
      claim,
      source: { kind: 'pat', repository: repository.id, token: () => 'test-pat' },
      authorize: async () => {},
      publish: (jobs) => scans.publish(claim, jobs, ['boxlite']),
    })
    const checked: number[] = []
    let hiddenStatus = 404
    const fetch = jest.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
      const path = new URL(String(input)).pathname
      if (path === '/repositories/21') return Response.json(repository)
      const match = /^\/repos\/owner\/repo\/actions\/jobs\/(\d+)$/.exec(path)
      if (!match) throw new Error('Unexpected GitHub request ' + path)
      const id = Number(match[1])
      checked.push(id)
      if (id === 104) return new Response(null, { status: hiddenStatus })
      const status = id === 101 ? 'in_progress' : id === 102 ? 'completed' : 'queued'
      return Response.json({
        id,
        run_id: 55,
        labels: ['boxlite'],
        runner_id: null,
        status,
        conclusion: status === 'completed' ? 'cancelled' : null,
        completed_at: status === 'completed' ? '2026-01-01T00:00:00Z' : null,
      })
    })
    try {
      await scanner.reconcile(jobs, stop.signal)
      expect(fetch).not.toHaveBeenCalled()
      await scanner.reconcile(jobs.slice(0, 1), stop.signal)
      expect(checked.sort()).toEqual([101, 102, 103, 104])
      const keys = jobs.map(({ job }) => 'notice/0/' + job)
      const remaining = await pat.read(keys)
      expect(remaining.map((row) => row.key)).toEqual([keys[0], keys[3], keys[4]])
      expect((await pat.read(['job-fact/0/101', 'job-fact/0/102'])).map((row) => row.payload)).toMatchObject([
        { status: 'in_progress' },
        { status: 'completed' },
      ])
      hiddenStatus = 429
      await expect(scanner.reconcile([jobs[0], jobs[3]], stop.signal)).rejects.toMatchObject({ status: 429 })
      expect(await pat.read(keys)).toEqual(remaining)
      hiddenStatus = 404
      await scanner.reconcile([jobs[0], jobs[3]], stop.signal)
      expect(await pat.read(keys)).toEqual(remaining)
    } finally {
      await scanner.close()
      fetch.mockRestore()
    }
  })
  it('holds at most two scans, claims the third only after release, and closes all sessions on stop', async () => {
    const entered = deferred(),
      third = deferred(),
      release = deferred()
    let active = 0,
      maximum = 0,
      closed = 0
    const worker = run(async (claim) => {
      leases.push(claim)
      return {
        queued: async (signal) => {
          active++
          maximum = Math.max(maximum, active)
          if (leases.length === 2) entered.resolve()
          if (leases.length === 3) third.resolve()
          try {
            await new Promise<void>((resolve) => {
              const finish = () => {
                signal.removeEventListener('abort', finish)
                resolve()
              }
              signal.addEventListener('abort', finish, { once: true })
              release.promise.then(finish)
            })
            signal.throwIfAborted()
            return []
          } finally {
            active--
          }
        },
        publish: async () => {},
        close: async () => {
          closed++
        },
      }
    })
    const running = worker.run(stop.signal)
    try {
      await entered.promise
      expect(leases).toHaveLength(2)
      release.resolve()
      await third.promise
    } finally {
      stop.abort()
      release.resolve()
      await running
    }
    expect(maximum).toBe(2)
    expect(closed).toBe(3)
    expect(report).not.toHaveBeenCalled()
  })
  it('persists shared rate-limit backoff while scanning another installation', async () => {
    const completed = deferred()
    let limited: ScanClaim | undefined
    const worker = run(async (claim) => {
      leases.push(claim)
      return {
        queued: async () => {
          if (!limited) {
            limited = claim
            throw new GitHubRequestError(429, false, Date.now() + 120000)
          }
          return []
        },
        publish: async () => {},
        close: async () => {
          if (leases.length >= 3) completed.resolve()
        },
      }
    })
    const running = worker.run(stop.signal)
    try {
      await completed.promise
    } finally {
      stop.abort()
      await running
    }
    expect(new Set(leases.map((claim) => claim.scope.installation.id)).size).toBe(3)
    expect(report).toHaveBeenCalledWith(expect.any(GitHubRequestError), 'compensation')
    expect(await queue.claim('another-replica')).toBeUndefined()
  })
  it('retries failed credential retirement before reusing that lane', async () => {
    const closed = deferred(),
      reported = deferred(),
      failure = new Error('revoke unavailable')
    report.mockImplementation(() => reported.resolve())
    const close = jest.fn().mockRejectedValueOnce(failure).mockResolvedValue(undefined)
    const worker = run(async (claim) => ({
      queued: async () => [],
      publish: async () => {},
      close: async () => {
        await close()
        closed.resolve()
      },
    }))
    const running = worker.run(stop.signal)
    try {
      await Promise.all([closed.promise, reported.promise])
    } finally {
      stop.abort()
      await running
    }
    expect(close.mock.calls.length).toBeGreaterThanOrEqual(2)
    expect(report).toHaveBeenCalledWith(failure, 'compensation')
  })
})
