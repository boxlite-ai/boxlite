import assert from 'node:assert/strict'
import { spawn, spawnSync, type ChildProcess } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { appendFileSync, closeSync, mkdirSync, mkdtempSync, openSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { createServer as createHttpServer } from 'node:http'
import { tmpdir } from 'node:os'
import { fileURLToPath } from 'node:url'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { load } from 'js-yaml'
import { clickHouseStartupScript } from '../stack/providers/gcp/clickhouse.ts'
import { runnerLogConfig } from '../stack/runner-log-config.ts'
import { runnerLogPolicy } from '../stack/runner-log-service.ts'

const host = '127.0.0.1'
const collector = new URL('../../../otel-collector/', import.meta.url)

async function ports(count: number) {
  const servers = Array.from({ length: count }, () => createServer())
  try {
    return await Promise.all(servers.map(async server => {
      server.listen(0, host)
      await once(server, 'listening')
      const address = server.address()
      assert(address && typeof address !== 'string')
      return address.port
    }))
  } finally {
    for (const server of servers) server.close()
  }
}

async function eventually(label: string, check: () => Promise<boolean>, attempts = 120) {
  for (let attempt = 0; attempt < attempts; attempt++) {
    if (await check()) return
    await delay(200)
  }
  assert.fail('Timed out waiting for ' + label)
}

async function stop(child: ChildProcess, signal: NodeJS.Signals = 'SIGTERM') {
  if (child.exitCode !== null || child.signalCode !== null) return
  const exit = once(child, 'exit')
  child.kill(signal)
  const timeout = setTimeout(() => child.kill('SIGKILL'), 5000)
  try { await exit } finally { clearTimeout(timeout) }
}

function services(t: TestContext, dir: string) {
  const children: ChildProcess[] = []
  t.after(async () => {
    for (const child of children.reverse()) await stop(child)
    rmSync(dir, { recursive: true, force: true })
  })
  return async (command: string, args: string[], env: NodeJS.ProcessEnv, probe: string) => {
    const fd = openSync(join(dir, command + '.log'), 'a')
    const child = spawn(command, args, { cwd: dir, env: { PATH: process.env.PATH, ...env }, stdio: ['ignore', fd, fd] })
    closeSync(fd)
    await once(child, 'spawn')
    children.push(child)
    await eventually(command, async () => {
      assert(child.exitCode === null && !child.signalCode, command + ' exited during startup')
      const response = await fetch(probe, { signal: AbortSignal.timeout(1000) }).catch(() => undefined)
      await response?.body?.cancel()
      return response?.ok ?? false
    })
    return child
  }
}

function logTables() {
  const script = clickHouseStartupScript({
    database: 'otel', writerUsername: 'otel_writer', readerUsername: 'otel_reader',
    adminRef: 'admin', writerRef: 'writer', readerRef: 'reader',
  })
  const encoded = /printf '%s' '([A-Za-z0-9+/=]+)' \| base64 -d/.exec(script)?.[1]
  assert.ok(encoded, 'expected an embedded ClickHouse schema in the startup script')
  const schema = Buffer.from(encoded, 'base64').toString()
  const tables = schema.match(/CREATE TABLE IF NOT EXISTS `otel`\.`otel_(?:internal_)?logs`[^;]+;/g)
  assert.ok(tables, 'expected log tables in the ClickHouse schema')
  assert.equal(tables.length, 2)
  return tables
}

async function startPipeline(t: TestContext, offline: boolean, configApi = 'http://127.0.0.1:1/api') {
  const [db, otlp, health, grpc, metrics, api, stats] = await ports(7)
  const dir = mkdtempSync(join(tmpdir(), 'runner-logs-'))
  const launch = services(t, dir)
  const password = randomUUID()
  const endpoint = 'http://' + host + ':' + otlp
  const database = 'http://' + host + ':' + db
  const runner = 'http://' + host + ':' + api
  const home = join(dir, 'home')
  mkdirSync(join(home, 'logs'), { recursive: true })
  mkdirSync(join(dir, 'state'))
  writeFileSync(join(dir, 'db.xml'), `<clickhouse>
    <listen_host>${host}</listen_host><http_port>${db}</http_port>
    <path>./data/</path><tmp_path>./tmp/</tmp_path>
    <users><default><password>${password}</password><networks><ip>${host}</ip></networks>
    <profile>default</profile><quota>default</quota></default></users>
    <profiles><default/></profiles><quotas><default/></quotas></clickhouse>`)
  await launch('clickhouse', ['server', '--config-file', 'db.xml'], { CLICKHOUSE_WATCHDOG_ENABLE: '0' }, database + '/ping')
  async function sql(body: string) {
    const response = await fetch(database, { method: 'POST', body, signal: AbortSignal.timeout(5000),
      headers: { 'X-ClickHouse-User': 'default', 'X-ClickHouse-Key': password } })
    assert.equal(response.status, 200, 'ClickHouse query failed: ' + body)
    return (await response.text()).trim()
  }
  for (const query of ['CREATE DATABASE otel', ...logTables()]) await sql(query)

  const base = load(readFileSync(new URL('config.yaml', collector), 'utf8')) as any
  base.receivers.otlp.protocols.http.endpoint = host + ':' + otlp
  base.extensions.healthcheckv2.http.endpoint = host + ':' + health
  base.extensions.healthcheckv2.grpc.endpoint = host + ':' + grpc
  delete base.exporters.boxlite_exporter.redis
  base.service.telemetry = { metrics: { level: 'none' } }
  writeFileSync(join(dir, 'base.yaml'), JSON.stringify(base))
  const startCenter = () => launch('boxlite-otel-collector',
    ['--config', 'base.yaml', '--config', fileURLToPath(new URL('internal-logs.yaml', collector))],
    { CLICKHOUSE_ENDPOINT: database, CLICKHOUSE_USERNAME: 'default', CLICKHOUSE_PASSWORD: password,
      BOXLITE_API_URL: configApi }, 'http://' + host + ':' + health + '/health/status')
  if (!offline) await startCenter()

  const config = JSON.parse(runnerLogConfig())
  config.exporters.prometheus.endpoint = host + ':' + metrics
  config.service.telemetry = { metrics: { readers: [
    { pull: { exporter: { prometheus: { host, port: stats } } } },
  ] } }
  writeFileSync(join(dir, 'reader.json'), JSON.stringify(config))
  const startReader = () => launch('otelcol-contrib',
    ['--config', 'reader.json', '--feature-gates=+stanza.synchronousLogEmitter'],
    { RUNNER_HOME: home, STATE_DIRECTORY: join(dir, 'state'), RUNNER_NAME: 'test-host', OTLP_ENDPOINT: endpoint },
    'http://' + host + ':' + metrics + '/metrics')
  const reader = await startReader()
  // The metrics server opens before filelog's first 200 ms poll. That poll skips existing bytes.
  await delay(1000)
  return { home, api, runner, launch, endpoint, sql, reader, startCenter, startReader, dir, stats }
}

type Pipeline = Awaited<ReturnType<typeof startPipeline>>

async function startRunner({ home, api, runner, launch, endpoint }: Pipeline) {
  const token = randomUUID()
  await launch('boxlite-runner', [], {
    BOXLITE_HOME_DIR: home, API_PORT: String(api), API_VERSION: '1', BOXLITE_RUNNER_TOKEN: token,
    BOXLITE_API_URL: 'http://127.0.0.1:1', RUNNER_DOMAIN: 'localhost', INTER_BOX_NETWORK_ENABLED: 'false',
    OTEL_LOGGING_ENABLED: 'true', OTEL_EXPORTER_OTLP_ENDPOINT: endpoint, RUST_LOG: 'info',
    INSECURE_REGISTRIES: process.env.INSECURE_REGISTRIES,
  }, runner + '/')
  async function request(path: string, body?: object) {
    const response = await fetch(runner + path, {
      headers: { Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' },
      method: body ? 'POST' : 'GET', body: JSON.stringify(body), signal: AbortSignal.timeout(45000),
    })
    await response.body?.cancel()
    return response.status
  }
  const image = process.env.RUNNER_LOG_IMAGE || 'docker.io/library/alpine:3.21'
  const create = (id: string, image: string, outboundEnabled = false) => request('/boxes', {
    id, image, cpuQuota: 1, memoryQuota: 0.5, storageQuota: 2, osUser: 'root', outboundEnabled, skipStart: false,
  })
  return { request, create, image }
}

function localRecords(home: string, runtimeId: string) {
  return [join(home, 'logs'), join(home, 'boxes', runtimeId, 'logs')].map((path, i) => {
    const prefix = i ? 'boxlite-shim.log' : 'boxlite.log'
    const filename = readdirSync(path).find(f => f.startsWith(prefix))
    assert.ok(filename, 'missing local log file for ' + prefix)
    const file = join(path, filename)
    const records = readFileSync(file, 'utf8').match(/^\d{4}-\d\d-\d\dT\S+\s+\w+/gm)
    assert(records?.length, 'no local records in ' + prefix)
    const service = i ? 'boxlite-shim' : 'boxlite-runtime'
    const keys = records.map(record => {
      const [timestamp, severity] = record.split(/\s+/)
      return [service, timestamp, severity].join('\t')
    })
    return { file, count: records.length, keys }
  })
}

type Records = ReturnType<typeof localRecords>
const internal = 'otel.otel_internal_logs'

async function recover({ dir, stats, sql, reader, startCenter, startReader }: Pipeline, files: Records) {
  await eventually('OTLP retry', async () => readFileSync(join(dir, 'otelcol-contrib.log'), 'utf8').includes('Will retry'))
  await eventually('all local records accepted', async () => {
    const text = await (await fetch('http://' + host + ':' + stats + '/metrics')).text()
    const accepted = text.split('\n').filter(line => line.startsWith('otelcol_receiver_accepted_log_records'))
    return accepted.reduce((sum, line) => sum + Number(line.split(' ').at(-1)), 0) === files[0].count + files[1].count
  })
  assert.equal(await sql('SELECT count() FROM ' + internal), '0')
  await stop(reader, 'SIGKILL')
  // Ensure the restarted reader can only recover these records from its durable queue.
  for (const { file } of files) renameSync(file, file + '.hidden')
  await startCenter()
  await startReader()
}

async function verify({ sql }: Pipeline, files: Records, runtimeId: string, missing: string, offline: boolean) {
  const counts = `SELECT countIf(ServiceName='boxlite-runtime'), countIf(ServiceName='boxlite-shim') FROM ${internal}`
  const expected = files.map(f => f.count).join('\t')
  await eventually('runtime and shim counts ' + expected, async () => {
    const actual = await sql(counts)
    return actual === expected
  })
  const received = await sql(`SELECT ServiceName, formatDateTime(Timestamp, '%Y-%m-%dT%H:%i:%S.%fZ', 'UTC'),
    SeverityText FROM ${internal}`)
  assert.deepEqual(received.split('\n').sort(), files.flatMap(f => f.keys).sort())
  assert.equal(await sql(`SELECT count() FROM ${internal} WHERE ResourceAttributes['host.name'] != 'test-host'
    OR ServiceName NOT IN ('boxlite-runtime','boxlite-shim')
    OR (ServiceName='boxlite-shim' AND LogAttributes['runtime_id'] != '${runtimeId}')`), '0')
  assert(Number(await sql(`SELECT count() FROM ${internal} WHERE SeverityText='ERROR' AND position(Body, '${missing}') > 0`)) > 0)
  if (!offline) await eventually('ordinary Runner logs', async () =>
    Number(await sql("SELECT count() FROM otel.otel_logs WHERE ServiceName='boxlite-runner'")) > 0)
  assert.equal(await sql("SELECT count() FROM otel.otel_logs WHERE ServiceName IN ('boxlite-runtime','boxlite-shim')"), '0')
}

async function verifyGvproxy({ sql, home }: Pipeline, shimFile: string) {
  const fields = ['heap_alloc_mb', 'sys_mb', 'num_gc', 'goroutines', 'cgo_calls']
  const query = `SELECT Body, LogAttributes FROM ${internal} WHERE ServiceName='boxlite-shim'
    AND position(Body, 'gvproxy runtime metrics ') > 0 LIMIT 1 FORMAT JSONEachRow`
  // The Go bridge samples every 30 seconds. Wait for a real sample after startup.
  await eventually('gvproxy sample in ClickHouse', async () => Boolean(await sql(query)), 225)
  const { Body, LogAttributes } = JSON.parse(await sql(query))
  assert.ok(readFileSync(shimFile, 'utf8').split('\n').includes(Body))
  for (const field of fields) {
    const value = Body.split(' ').find((part: string) => part.startsWith(field + '='))?.split('=')[1]
    assert.match(value, /^\d+$/)
    assert.equal(LogAttributes['gvproxy.' + field], value, field)
  }
  assert.deepEqual(Object.keys(LogAttributes).filter(k => k.startsWith('gvproxy.')).sort(),
    fields.map(field => 'gvproxy.' + field).sort())

  // Replay the observed prefix with partial data and lookalikes in separate files.
  const prefix = Body.split('gvproxy runtime metrics ')[0]
  const partial = prefix + 'gvproxy runtime metrics cgo_calls=0 sys_mb=12x id=7 heap_alloc_mb=3'
  const unrelated = partial.replace('gvproxy:', 'other:')
  const logs = join(home, 'boxes', 'boundary', 'logs')
  mkdirSync(logs, { recursive: true })
  writeFileSync(join(logs, 'boxlite-shim.log'), partial + '\n' + unrelated + '\n')
  writeFileSync(join(home, 'logs', 'boxlite.log'), partial + '\n')
  const boundary = `SELECT ServiceName, Body, LogAttributes FROM ${internal}
    WHERE position(Body, 'sys_mb=12x') > 0 FORMAT JSONEachRow`
  await eventually('partial gvproxy records', async () => (await sql(boundary)).split('\n').length === 3)
  const rows = (await sql(boundary)).split('\n').map(line => JSON.parse(line))
  assert.deepEqual(rows.map(row => [row.ServiceName, row.Body]).sort(), [
    ['boxlite-runtime', partial], ['boxlite-shim', partial], ['boxlite-shim', unrelated],
  ].sort())
  for (const row of rows) {
    const attributes = Object.fromEntries(Object.entries(row.LogAttributes).filter(([k]) => k.startsWith('gvproxy.')))
    const isSample = row.ServiceName === 'boxlite-shim' && row.Body === partial
    assert.deepEqual(attributes, isSample ? { 'gvproxy.cgo_calls': '0', 'gvproxy.heap_alloc_mb': '3' } : {})
  }
}

async function run(t: TestContext, offline: boolean) {
  const pipeline = await startPipeline(t, offline)
  const { home } = pipeline
  const { request, create, image } = await startRunner(pipeline)
  const id = 'test-' + randomUUID().slice(0, 8)
  const missing = 'missing-' + randomUUID().slice(0, 8)
  assert.equal(await create(id, image, !offline), 201)
  try {
    assert.equal(await request('/v1/boxes/' + id + '/metrics'), 200)
    const boxes = readdirSync(join(home, 'boxes'))
    assert.equal(boxes.length, 1)
    const [runtimeId] = boxes
    assert.match(runtimeId, /^[\w-]+$/)
    assert.equal(await create(missing, image.replace(/:[^/:]+$/, '') + ':' + missing), 500)
    await request('/boxes/' + missing + '/destroy', {})
    const files = localRecords(home, runtimeId)
    t.diagnostic('Local records by source: ' + files.map(f => f.count).join(' runtime, ') + ' shim')
    if (offline) await recover(pipeline, files)
    await verify(pipeline, files, runtimeId, missing, offline)
    if (!offline) await verifyGvproxy(pipeline, files[1].file)
  } finally {
    await request('/boxes/' + id + '/stop', { force: false })
    await request('/boxes/' + id + '/destroy', {})
  }
}

test('real Box startup and failed image pull route diagnostics only to the internal table', t => run(t, false))
test('a killed reader recovers offline diagnostics without the source files', t => run(t, true))

test('credentials are masked before queue persistence and stay masked after replay', async t => {
  const { home, dir, reader, startCenter, startReader, sql } = await startPipeline(t, true)
  const secret = randomUUID()
  const timestamp = new Date().toISOString()
  const runtime = join(home, 'logs', 'boxlite.log')
  const logs = join(home, 'boxes', 'probe', 'logs')
  mkdirSync(logs, { recursive: true })
  const shim = join(logs, 'boxlite-shim.log')
  writeFileSync(runtime, `${timestamp} INFO request Authorization: Bearer a-${secret}\n  b-${secret}\n` +
    `${timestamp} WARN session Cookie: c-${secret}\n`)
  writeFileSync(shim, `${timestamp} INFO pull https://d-${secret}@example.invalid/path\n` +
    `${timestamp} ERROR failed stderr: e-${secret}\n`)
  const expected = ['request Authorization: [REDACTED]', 'session Cookie: [REDACTED]',
    'pull https://[REDACTED]@example.invalid/path', 'failed stderr: [REDACTED]']
  const state = join(dir, 'state')
  const persisted = () => Buffer.concat(readdirSync(state).map(file => readFileSync(join(state, file))))
  await eventually('four masked queue records', async () => {
    const data = persisted()
    return expected.every(value => data.includes(value))
  })
  await stop(reader, 'SIGKILL')
  assert.equal(persisted().includes(secret), false)
  for (const file of [runtime, shim]) renameSync(file, file + '.hidden')
  await startCenter()
  await startReader()
  await eventually('masked replay', async () => await sql('SELECT count() FROM ' + internal) === '4')
  const rows = await sql('SELECT Body, LogAttributes, ResourceAttributes FROM ' + internal)
  assert.equal(rows.includes(secret), false)
  for (const value of expected) assert.ok(rows.includes(value), value)
})

async function sendLog(endpoint: string, body: string, headers: Record<string, string> = {}) {
  const response = await fetch(endpoint + '/v1/logs', {
    method: 'POST', headers: { 'Content-Type': 'application/json', ...headers },
    body: JSON.stringify({ resourceLogs: [{ scopeLogs: [{ logRecords: [{
      timeUnixNano: String(BigInt(Date.now()) * 1000000n), body: { stringValue: body },
    }] }] }] }), signal: AbortSignal.timeout(5000),
  })
  assert.equal(response.status, 200, await response.text())
}

test('disabling the reader stops file ingestion while ordinary OTLP continues', async t => {
  const { reader, endpoint, sql, home, startReader } = await startPipeline(t, false)
  const file = join(home, 'logs', 'boxlite.log')
  const write = (label: string) => appendFileSync(file, new Date().toISOString() + ' INFO ' + label + '\n')
  write('before-stop')
  await eventually('active reader', async () => await sql('SELECT count() FROM ' + internal) === '1')
  const exit = once(reader, 'exit', { signal: AbortSignal.timeout(5000) })
  // Restrict the production policy to the test child, even on a live Runner host.
  const result = spawnSync('/bin/bash', ['-c', `
    systemctl() {
      [[ "$*" == "disable --now boxlite-runner-logs" ]] && kill -TERM "$READER_PID"
    }
    ${runnerLogPolicy(false).enforce}`], { env: { PATH: '/nonexistent', READER_PID: String(reader.pid) } })
  assert.equal(result.status, 100)
  await exit
  write('while-stopped')
  await sendLog(endpoint, 'ordinary-during-stop')
  await eventually('ordinary delivery', async () =>
    await sql("SELECT count() FROM otel.otel_logs WHERE Body='ordinary-during-stop'") === '1')
  assert.equal(await sql('SELECT count() FROM ' + internal), '1')
  await startReader()
  await delay(1000)
  write('after-start')
  await eventually('reader resumed', async () =>
    await sql("SELECT count() FROM " + internal + " WHERE endsWith(Body, 'after-start')") === '1')
})

test('only ordinary requests reach a tenant with a working Box token', async t => {
  const token = randomUUID()
  const forwarded: Buffer[] = []
  const server = createHttpServer((req, res) => {
    if (req.method === 'GET' && req.url === '/organizations/otel-config/by-box-auth-token/' + token) {
      res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify({ endpoint: tenant }))
    } else if (req.method === 'POST' && req.url === '/v1/logs') {
      const chunks: Buffer[] = []
      req.on('data', chunk => chunks.push(chunk))
      req.on('end', () => {
        forwarded.push(Buffer.concat(chunks))
        res.writeHead(200).end()
      })
    } else res.writeHead(404).end()
  })
  server.listen(0, host)
  await once(server, 'listening')
  t.after(() => { server.close() })
  const address = server.address()
  assert.ok(address && typeof address !== 'string')
  const tenant = 'http://' + host + ':' + address.port
  const { endpoint, sql } = await startPipeline(t, false, tenant)
  const headers = { 'box-auth-token': token }
  await sendLog(endpoint, 'ordinary-first', headers)
  await eventually('tenant control', async () => forwarded.some(data => data.includes('ordinary-first')))
  await sendLog(endpoint, 'private-marker', { ...headers, 'X-BoxLite-Log-Source': 'internal' })
  await eventually('internal delivery', async () =>
    await sql("SELECT count() FROM " + internal + " WHERE Body='private-marker'") === '1')
  await sendLog(endpoint, 'ordinary-last', headers)
  await eventually('tenant still reachable', async () => forwarded.some(data => data.includes('ordinary-last')))
  assert.equal(await sql("SELECT count() FROM otel.otel_logs WHERE Body='private-marker'"), '0')
  assert.equal(forwarded.some(data => data.includes('private-marker')), false)
})
