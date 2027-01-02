import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import http2 from 'node:http2'
import https from 'node:https'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { Evaluator, Lexer, Parser, data } from '@actions/expressions'
import { load } from 'js-yaml'

const root = new URL('../../../../', import.meta.url)
const read = (path: string) => readFileSync(new URL(path, root), 'utf8')
const workflow = load(read('.github/workflows/perf-cloud.yml')) as any
const steps: any[] = workflow.jobs.tti.steps
const step = (name: string) => {
  const found = steps.find((candidate) => candidate.name === name)
  assert.ok(found, `missing step: ${name}`)
  return found
}

const caseUrl = new URL('apps/e2e/computesdk/tti.mjs', root)
type Reply = [status: number, body?: unknown, delayMs?: number]
type Call = { method: string; path: string; body: any; key?: string }
type Tls = {
  key: Buffer
  cert: Buffer
  certPath: string
  http1Only?: boolean
  maxConcurrentStreams?: number
  dropFirstConnection?: boolean
}
type Handler = (
  request: http2.Http2ServerRequest | import('node:http').IncomingMessage,
  response: http2.Http2ServerResponse | import('node:http').ServerResponse,
) => Promise<void>
const node22: Reply = [200, { exit_code: 0, stdout: 'v22', stderr: '' }]

/** A two-day certificate for 127.0.0.1 from `openssl`; the case trusts it through NODE_EXTRA_CA_CERTS. */
const issueCertificate = (directory: string): Tls => {
  const key = join(directory, 'key.pem')
  const certPath = join(directory, 'cert.pem')
  const result = spawnSync(
    'openssl',
    [
      'req',
      '-x509',
      '-newkey',
      'ec',
      '-pkeyopt',
      'ec_paramgen_curve:prime256v1',
      '-nodes',
      '-keyout',
      key,
      '-out',
      certPath,
      '-days',
      '2',
      '-subj',
      '/CN=127.0.0.1',
      '-addext',
      'subjectAltName=IP:127.0.0.1',
    ],
    { encoding: 'utf8' },
  )
  assert.equal(result.status, 0, `openssl could not issue a test certificate: ${result.stderr}`)
  return { key: readFileSync(key), cert: readFileSync(certPath), certPath }
}

/**
 * Run the case against a fake API. `exec` answers the command of the nth created box.
 * `tls` serves HTTPS: HTTP/2 by default, or HTTP/1.1 only with `http1Only`.
 */
const runCase = async (
  boxes: number,
  { create = () => [201, {}], exec = () => node22 }: Partial<Record<'create' | 'exec', (n: number) => Reply>> = {},
  tls?: Tls,
) => {
  const calls: Call[] = []
  const live = new Set<string>()
  const protocols = new Set<string>()
  let created = 0
  let peak = 0
  let sessions = 0
  const answer = ({ method, path }: Call): Reply => {
    if (path === '/v1/me') return [200, { path_prefix: 'org' }]
    if (path === '/redirected') return [403]
    const id = path.split(/[/?]/)[4]
    if (method === 'POST' && path === '/v1/org/boxes') {
      const box = `box${++created}`
      const [status, body, delay] = create(created)
      if (status === 201) live.add(box)
      peak = Math.max(peak, live.size)
      return [status, status === 201 ? { box_id: box } : body, delay]
    }
    if (method === 'DELETE') return live.delete(id) ? [204] : [404]
    if (path.includes('/executions/')) return [200, { status: 'completed', exit_code: 0 }]
    return exec(Number(id.slice(3)))
  }
  const handler: Handler = async (request, response) => {
    let text = ''
    for await (const chunk of request) text += chunk
    const call = {
      method: request.method ?? '',
      path: request.url ?? '',
      body: text && JSON.parse(text),
      key: request.headers.authorization,
    }
    calls.push(call)
    protocols.add(request.httpVersion)
    const [status, body, delay = 0] = answer(call)
    if (status === 307) response.setHeader('Location', '/redirected')
    setTimeout(() => {
      response.statusCode = status
      response.end(body === undefined ? '' : JSON.stringify(body))
    }, delay)
  }
  const server = tls
    ? tls.http1Only
      ? https.createServer({ key: tls.key, cert: tls.cert, ALPNProtocols: ['http/1.1'] }, handler)
      : http2
          .createSecureServer(
            {
              key: tls.key,
              cert: tls.cert,
              ...(tls.maxConcurrentStreams && { settings: { maxConcurrentStreams: tls.maxConcurrentStreams } }),
            },
            handler,
          )
          .on('session', () => sessions++)
    : createServer(handler)
  if (tls?.dropFirstConnection) {
    let dropped = false
    // The first TLS socket dies before its handshake: a dial that never carried a request.
    server.on('connection', (socket) => {
      if (!dropped) {
        dropped = true
        socket.destroy()
      }
    })
  }
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-'))
  try {
    await once(server.listen(0, '127.0.0.1'), 'listening')
    const port = (server.address() as AddressInfo).port
    const file = join(directory, 'tti.json')
    const page = join(directory, 'summary.md')
    const child = spawn(process.execPath, [fileURLToPath(caseUrl), String(boxes), file], {
      env: {
        PATH: process.env.PATH,
        BOXLITE_API_URL: `${tls ? 'https' : 'http'}://127.0.0.1:${port}/`,
        BOXLITE_API_KEY: 'stage-key',
        STAGE: 'prod',
        DEPLOYED_SHA: 'a'.repeat(40),
        GITHUB_STEP_SUMMARY: page,
        ...(tls && { NODE_EXTRA_CA_CERTS: tls.certPath }),
      },
    })
    let output = ''
    child.stdout.on('data', (chunk) => (output += chunk))
    child.stderr.on('data', (chunk) => (output += chunk))
    const [status] = await once(child, 'close')
    const summary = readFileSync(page, 'utf8')
    return {
      status,
      output,
      summary,
      result: JSON.parse(readFileSync(file, 'utf8')),
      calls,
      live,
      peak,
      sessions,
      protocols: [...protocols],
    }
  } finally {
    server.close()
    rmSync(directory, { recursive: true, force: true })
  }
}

test('the benchmark refuses redirects on authenticated requests', async () => {
  const { status, calls } = await runCase(1, { create: () => [307] })
  assert.equal(status, 1)
  assert.deepEqual(
    calls.map(({ path }) => path),
    ['/v1/me', '/v1/org/boxes'],
  )
})

test('a create response without a box ID fails before exec or delete', async () => {
  const { status, calls, result } = await runCase(3, {
    create: (n) => [200, [{}, { box_id: ' ' }, { box_id: 123 }][n - 1]],
  })
  assert.equal(status, 1)
  assert.equal(calls.length, 4)
  for (const box of result.boxes) assert.match(box.error, /box_id/)
})

test('the case creates every box at once, times it through node -v and deletes it', async () => {
  const { status, summary, result, calls, live, peak } = await runCase(100, {
    create: () => [201, {}, 150],
    exec: () => [node22[0], node22[1], 100],
  })
  assert.equal(status, 0)
  assert.match(summary, /TTI on prod/)
  assert.match(summary, /\| Boxes ready \| 100 \/ 100 \|/)
  assert.ok(summary.includes('a'.repeat(40)))
  assert.equal(peak, 100)
  assert.equal(live.size, 0)
  assert.equal(result.boxes.length, 100)
  // Both waits count toward the time.
  assert.ok(result.boxes.every(({ ttiMs }: { ttiMs: number }) => ttiMs >= 245))
  assert.ok(calls.every(({ key }) => key === 'Bearer stage-key'))
  assert.equal(calls.filter(({ path }) => path === '/v1/me').length, 1)
  const { name, ...box } = calls.find(({ path }) => path === '/v1/org/boxes')?.body ?? {}
  assert.match(name, /^perf-cloud-[0-9a-f-]{36}$/)
  assert.deepEqual(box, { image: 'node:22-alpine', cpus: 1, memory_mib: 128 })
  const command = calls.find(({ path }) => path.endsWith('/exec'))?.body
  assert.deepEqual(command, { command: 'sh', args: ['-c', 'node -v'], sync: true, timeout_seconds: 30 })
})

test('an HTTPS API that speaks HTTP/2 receives the whole run on one session', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-tls-'))
  try {
    const { status, result, sessions, protocols, calls } = await runCase(
      100,
      { create: () => [201, {}, 150], exec: () => [node22[0], node22[1], 100] },
      issueCertificate(directory),
    )
    assert.equal(status, 0)
    assert.equal(result.boxes.length, 100)
    assert.ok(result.boxes.every(({ ttiMs }: { ttiMs: number }) => ttiMs >= 245))
    assert.deepEqual(protocols, ['2.0'])
    assert.equal(sessions, 1)
    assert.ok(calls.every(({ key }) => key === 'Bearer stage-key'))
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('a server that limits streams per session gets one more session per full one', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-tls-'))
  try {
    const tls = { ...issueCertificate(directory), maxConcurrentStreams: 40 }
    const { status, result, sessions } = await runCase(100, {}, tls)
    assert.equal(status, 0)
    assert.equal(result.boxes.length, 100)
    // 100 creates over sessions of 40 streams: 40, 40 and 20.
    assert.equal(sessions, 3)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('a dial that dies before its handshake is retried once without repeating the request', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-tls-'))
  try {
    const tls = { ...issueCertificate(directory), dropFirstConnection: true }
    const { status, result, sessions, calls } = await runCase(100, {}, tls)
    assert.equal(status, 0)
    assert.equal(result.boxes.length, 100)
    assert.equal(sessions, 1)
    assert.equal(calls.filter(({ path }) => path === '/v1/me').length, 1)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('an HTTPS API without HTTP/2 falls back to fetch for every request', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-tls-'))
  try {
    const tls = { ...issueCertificate(directory), http1Only: true }
    const { status, result, protocols, calls } = await runCase(100, {}, tls)
    assert.equal(status, 0)
    assert.equal(result.boxes.length, 100)
    assert.deepEqual(protocols, ['1.1'])
    assert.equal(calls.filter(({ path }) => path === '/v1/me').length, 1)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('one failed create or command fails the run, and created boxes are still deleted', async () => {
  for (const [fake, reason] of [
    [{ create: (n: number): Reply => (n === 3 ? [429, { message: 'quota' }] : [201]) }, /1 failed: .*429.*quota/],
    [{ exec: (n: number): Reply => (n === 3 ? [200, { exit_code: 127, stderr: 'no node' }] : node22) }, /127: no node/],
    [{ exec: (n: number): Reply => (n === 3 ? [500, { message: 'broken' }] : node22) }, /HTTP 500.*broken/],
  ] as const) {
    const { status, output, summary, live } = await runCase(5, fake)
    assert.equal(status, 1)
    assert.match(summary, /\| Boxes ready \| 4 \/ 5 \|/)
    assert.match(output, reason)
    assert.equal(live.size, 0)
  }
})

test('a run where every box failed shows no time', async () => {
  const { status, summary } = await runCase(5, { create: () => [503] })
  assert.equal(status, 1)
  assert.match(summary, /\| Boxes ready \| 0 \/ 5 \|/)
  assert.match(summary, /\| Median \| n\/a \|/)
  assert.doesNotMatch(summary, /\b0 ms\b|NaN|Infinity/)
})

test('an API that starts the command in the background is polled for its result', async () => {
  const { status, calls } = await runCase(2, { exec: () => [201, { execution_id: 'run/1' }] })
  assert.equal(status, 0)
  assert.equal(calls.filter(({ path }) => path.endsWith('/executions/run%2F1')).length, 2)
})

test('a symlinked script still runs, and an unreachable API fails with its reason', () => {
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-'))
  try {
    const link = join(directory, 'link.mjs')
    symlinkSync(fileURLToPath(caseUrl), link)
    const { status, stdout } = spawnSync(process.execPath, [link, '2', join(directory, 'tti.json')], {
      encoding: 'utf8',
      env: { PATH: process.env.PATH, BOXLITE_API_URL: 'http://127.0.0.1:1', BOXLITE_API_KEY: 'stage-key' },
    })
    assert.equal(status, 1)
    assert.match(stdout, /2 failed: fetch failed/)
    assert.match(stdout, /\| Boxes ready \| 0 \/ 2 \|/)
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('percentiles drop 5% of the times from each end, as ComputeSDK does', async () => {
  const { summarize } = await import(caseUrl.href)
  const times = Array.from({ length: 100 }, (_, index) => 100 - index)
  assert.deepEqual(summarize(times), { median: 50.5, p95: 91, p99: 95, slowest: 100 })
  assert.deepEqual(summarize([5, 1, 3]), { median: 3, p95: 5, p99: 5, slowest: 5 })
})

const STAGES = ['dev', 'stage', 'prod']
const keyOf = (stage: string) => `BOXLITE_${stage.toUpperCase()}_API_KEY`
const sweep = step('Remove boxes an earlier run left')

test('the health step rejects insecure overrides before any step receives a key', () => {
  const probe = step('Probe API health')
  assert.ok(steps.indexOf(probe) < steps.indexOf(sweep))
  for (const [url, allowed] of [
    ['https://custom.example.test:8443/api', true],
    ['http://custom.example.test', false],
    ['https:///missing-host', false],
    ['https://user:pass@custom.example.test', false],
    ['https://custom.example.test/?query', false],
    ['https://custom.example.test?', false],
    ['https://custom.example.test#', false],
  ] as const) {
    const result = spawnSync('bash', ['-eo', 'pipefail', '-c', `curl() { echo probed; }\n${probe.run}`], {
      cwd: root,
      encoding: 'utf8',
      env: { PATH: process.env.PATH, API_URL: url },
    })
    assert.equal(result.status === 0, allowed, url)
    assert.equal(result.stdout.includes('probed'), allowed, url)
  }
  assert.ok(steps.at(-1).if.includes(`steps.${probe.id}.outcome == 'success'`))
})

/** Evaluate one `${{ }}` expression the way Actions does. */
const evaluate = (
  source: string,
  stage: string,
  secrets: Record<string, string>,
  vars: Record<string, string> = {},
) => {
  const context = (values: Record<string, string>) =>
    new data.Dictionary(...Object.entries(values).map(([key, value]) => ({ key, value: new data.StringData(value) })))
  const tokens = new Lexer(source.trim().slice(3, -2)).lex().tokens
  const contexts = new data.Dictionary(
    { key: 'inputs', value: context({ stage }) },
    { key: 'secrets', value: context(secrets) },
    { key: 'vars', value: context(vars) },
  )
  return new Evaluator(new Parser(tokens, ['inputs', 'secrets', 'vars'], []).parse(), contexts)
    .evaluate()
    .coerceString()
}

test('each stage gets only its own key and URL', () => {
  assert.deepEqual(workflow.on.workflow_dispatch.inputs.stage.options, STAGES)
  assert.equal(workflow.on.workflow_dispatch.inputs.stage.default, 'dev')
  const secrets = Object.fromEntries(STAGES.map(keyOf).map((name) => [name, `value-of-${name}`]))
  const urls = ['https://api.dev.boxlite.ai', 'https://api.stage.boxlite.ai', 'https://api.boxlite.ai']
  STAGES.forEach((stage, index) => {
    const own = keyOf(stage)
    for (const key of [sweep.env.BOXLITE_E2E_API_KEY, step('Run the TTI case').env.BOXLITE_API_KEY]) {
      assert.equal(evaluate(key, stage, secrets), `value-of-${own}`)
      // A missing key must not fall through to another stage's.
      assert.equal(evaluate(key, stage, { ...secrets, [own]: '' }), '')
    }
    assert.equal(evaluate(workflow.env.API_URL, stage, {}), urls[index])
    const override = { [`BOXLITE_${stage.toUpperCase()}_API_URL`]: 'https://configured.example.test' }
    assert.equal(evaluate(workflow.env.API_URL, stage, {}, override), 'https://configured.example.test')
  })
})

test('a missing key stops the run before any box is created', () => {
  // macOS ships bash 3.2 here, even when PATH offers a newer one.
  const { status, stdout } = spawnSync('/bin/bash', ['-eo', 'pipefail', '-c', sweep.run], {
    encoding: 'utf8',
    env: { PATH: process.env.PATH, STAGE: 'prod', BOXLITE_E2E_API_KEY: '' },
  })
  assert.equal(status, 1)
  assert.match(stdout, /BOXLITE_PROD_API_KEY is not set/)
  assert.ok(steps.indexOf(sweep) < steps.indexOf(step('Run the TTI case')))
})

test('the benchmark queues with cloud E2E for its stage and never replaces a waiting run', () => {
  const e2e = load(read('.github/workflows/e2e-cloud.yml')) as any
  assert.equal(workflow.concurrency.group, 'e2e-cloud-${{ inputs.stage }}')
  assert.equal(e2e.concurrency.group.replace(" || 'dev'", ''), workflow.concurrency.group)
  assert.equal(workflow.concurrency['cancel-in-progress'], false)
  assert.equal(workflow.concurrency.queue, e2e.concurrency.queue)
})

test('only the benchmark and sweep steps receive a key', () => {
  const holders = steps.filter((candidate) => JSON.stringify(candidate).includes('secrets.')).map(({ name }) => name)
  assert.deepEqual(holders, ['Remove boxes an earlier run left', 'Run the TTI case', 'Remove boxes this run left'])
  assert.ok(!JSON.stringify([workflow.env, workflow.jobs.tti.env ?? {}]).includes('secrets.'))
  assert.deepEqual(workflow.permissions, { contents: 'read' })
  // No package installs, so only this repository's code runs with a key.
  assert.ok(!/npm|npx|repository:/.test(read('.github/workflows/perf-cloud.yml')))
})

test('both sweeps remove fresh boxes by the prefix the case gives them', () => {
  const prefix = /name: `([a-z-]+)\$\{randomUUID\(\)\}`/.exec(read('apps/e2e/computesdk/tti.mjs'))?.[1]
  assert.ok(prefix, 'the case must name its boxes')
  for (const name of ['Remove boxes an earlier run left', 'Remove boxes this run left']) {
    assert.ok(step(name).run.includes(`sweep.py --name-prefix ${prefix} --idle-minutes 1 --apply`), name)
  }
  const last = steps.at(-1)
  assert.equal(last.name, 'Remove boxes this run left')
  // `always()` is what runs the sweep after a failed or cancelled benchmark.
  assert.match(last.if, /^always\(\)/)
  assert.ok(Number(/sleep (\d+)/.exec(last.run)?.[1]) > 60, 'the newest box must pass the one-minute threshold')
})

test('the last sweep retries a failed delete, looks again for late boxes and reports what it could not remove', () => {
  const last = steps.at(-1)
  // Each character is one pass: `0` succeeds and `1` leaves a box behind.
  for (const [passes, status, expected] of [
    ['0000', 0, 2],
    ['1000', 0, 3],
    ['0100', 0, 4],
    ['0101', 1, 4],
    ['1111', 1, 4],
  ] as const) {
    const directory = mkdtempSync(join(tmpdir(), 'perf-sweep-'))
    try {
      const log = join(directory, 'log')
      writeFileSync(join(directory, 'sleep'), '#!/bin/sh\n', { mode: 0o755 })
      writeFileSync(
        join(directory, 'python3'),
        `#!/bin/bash\necho run >> "$LOG"\nn=$(wc -l < "$LOG")\nexit "\${PASSES:n-1:1}"\n`,
        { mode: 0o755 },
      )
      const run = spawnSync('bash', ['-eo', 'pipefail', '-c', last.run], {
        encoding: 'utf8',
        env: { PATH: `${directory}:${process.env.PATH}`, STAGE: 'prod', LOG: log, PASSES: passes },
      })
      assert.equal(run.status, status, passes)
      assert.ok(existsSync(log), 'the sweep never ran')
      assert.equal(readFileSync(log, 'utf8').trim().split('\n').length, expected, passes)
      assert.equal(run.stdout.includes('::error::'), status === 1, passes)
    } finally {
      rmSync(directory, { recursive: true, force: true })
    }
  }
})
