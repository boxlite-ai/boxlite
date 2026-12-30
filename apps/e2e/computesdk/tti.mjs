// ComputeSDK's sandbox TTI case without its packages: create every box at once and
// time each one from the create request until `node -v` succeeds. Box size, requests,
// time limits and statistics follow benchmarks/sandbox/tti.bench.ts and
// @computesdk/boxlite 1.0.15 at
// https://github.com/computesdk/benchmarks/tree/f011b92f914a71e3c7b048484b92b164d6fcc434
//
//   BOXLITE_API_URL=… BOXLITE_API_KEY=… node tti.mjs <boxes> <result.json>
//
// Requests go through http2.mjs, a copy of ComputeSDK's provider transport: a pool of HTTP/2
// sessions, so the burst leaves the runner on one connection instead of one per box.
import { randomUUID } from 'node:crypto'
import { appendFileSync, realpathSync, writeFileSync } from 'node:fs'
import http2 from 'node:http2'
import { requestHttp2 } from './http2.mjs'

const BOX = { image: 'node:22-alpine', cpus: 1, memory_mib: 128 }
const COMMAND = { command: 'sh', args: ['-c', 'node -v'], sync: true, timeout_seconds: 30 }
const LIMITS = { create: 120_000, command: 30_000, destroy: 15_000 }

/** Nearest-rank percentiles after dropping 5% of the times from each end. */
export function summarize(times) {
  const sorted = times.toSorted((a, b) => a - b)
  const cut = Math.floor(sorted.length * 0.05)
  const kept = sorted.slice(cut, sorted.length - cut)
  const rank = (p) => kept[Math.max(0, Math.ceil((p / 100) * kept.length) - 1)]
  const middle = kept.length / 2
  const median = Number.isInteger(middle) ? (kept[middle - 1] + kept[middle]) / 2 : kept[Math.floor(middle)]
  return { median, p95: rank(95), p99: rank(99), slowest: sorted.at(-1) }
}

/**
 * One request. HTTPS goes through the pooled HTTP/2 transport; a `null` from it means the origin
 * did not negotiate HTTP/2 and `fetch` sends the request instead. `timeoutMs` bounds the request.
 */
async function call(method, path, { body, timeoutMs } = {}) {
  const url = new URL(process.env.BOXLITE_API_URL.replace(/\/+$/, '') + path)
  const payload = body === undefined ? undefined : JSON.stringify(body)
  const headers = {
    Authorization: `Bearer ${process.env.BOXLITE_API_KEY}`,
    ...(payload !== undefined && { 'Content-Type': 'application/json' }),
  }
  let status
  let ok
  let text
  if (url.protocol === 'https:') {
    const response = await requestHttp2(
      http2,
      url.origin,
      url.pathname + url.search,
      method,
      headers,
      payload,
      true,
      timeoutMs,
    )
    if (response) ({ status, ok, text } = response)
  }
  if (text === undefined) {
    const response = await fetch(url, {
      method,
      redirect: 'error',
      signal: AbortSignal.timeout(timeoutMs),
      headers,
      body: payload,
    })
    ;({ status, ok } = response)
    text = await response.text()
  }
  if (!ok) throw new Error(`${method} returned HTTP ${status}: ${text.slice(0, 200)}`)
  return { status, data: text ? JSON.parse(text) : null }
}

async function runNode(box) {
  const { status, data } = await call('POST', `${box}/exec`, { body: COMMAND, timeoutMs: LIMITS.command })
  let result = data
  // An older API ignores `sync` and returns an execution to poll.
  while (status === 201) {
    result = (
      await call('GET', `${box}/executions/${encodeURIComponent(data.execution_id)}`, { timeoutMs: LIMITS.command })
    ).data
    if (['completed', 'killed', 'timed_out'].includes(result.status)) break
    await new Promise((resolve) => setTimeout(resolve, 250))
  }
  if (result.exit_code !== 0) throw new Error(`node -v exited with ${result.exit_code}: ${result.stderr ?? ''}`)
}

async function timeBox(boxesPath, createLimit) {
  const started = performance.now()
  let box
  try {
    const root = await boxesPath()
    // The prefix is how sweep.py finds a box that outlived its run.
    const body = { ...BOX, name: `perf-cloud-${randomUUID()}` }
    const { data } = await call('POST', root, { body, timeoutMs: createLimit })
    if (typeof data?.box_id !== 'string' || !data.box_id.trim()) throw new Error('Invalid box_id in create response')
    box = `${root}/${encodeURIComponent(data.box_id)}`
    await runNode(box)
    return { ttiMs: performance.now() - started }
  } catch (error) {
    // fetch hides a network failure's reason in its cause; http2 reports it as `code`.
    return { error: [error.message, error.cause?.code ?? error.code].filter(Boolean).join(': ') }
  } finally {
    if (box) {
      await call('DELETE', `${box}?force=true`, { timeoutMs: LIMITS.destroy }).catch((error) =>
        console.warn(`Could not delete a box: ${error.message}`),
      )
    }
  }
}

async function main([count, file]) {
  const expected = Number(count)
  if (!file || !Number.isInteger(expected) || expected < 1) throw new Error('usage: node tti.mjs <boxes> <result.json>')
  // As in the original, one shared lookup of the organization's path is part of every box's time.
  // Every create gets the same limit. The lookup also connects the first session, so the burst
  // itself does not wait for a dial.
  const createLimit = LIMITS.create
  let lookup
  const boxesPath = () =>
    (lookup ??= call('GET', '/v1/me', { timeoutMs: createLimit }).then(({ data }) =>
      ['/v1', data.path_prefix?.replace(/^\/+|\/+$/g, ''), 'boxes'].filter(Boolean).join('/'),
    ))
  const boxes = await Promise.all(Array.from({ length: expected }, () => timeBox(boxesPath, createLimit)))

  const times = boxes.flatMap(({ ttiMs }) => ttiMs ?? [])
  const summary = summarize(times)
  const { STAGE: stage = 'an unnamed stage', DEPLOYED_SHA: sha, GITHUB_STEP_SUMMARY: page } = process.env
  writeFileSync(file, JSON.stringify({ stage, sha, timestamp: new Date(), summary, boxes }, null, 2))

  const ms = (value) => (value === undefined || Number.isNaN(value) ? 'n/a' : `${Math.round(value)} ms`)
  const errors = Map.groupBy(
    boxes.flatMap(({ error }) => error ?? []),
    (error) => error,
  )
  const report = [
    `### ComputeSDK TTI on ${stage}`,
    '',
    '| Measure | Value |',
    '| --- | --- |',
    `| Boxes ready | ${times.length} / ${expected} |`,
    `| Median | ${ms(summary.median)} |`,
    `| p95 | ${ms(summary.p95)} |`,
    `| p99 (5% trimmed from each end) | ${ms(summary.p99)} |`,
    `| Slowest (untrimmed) | ${ms(summary.slowest)} |`,
    `| Deployed commit (from the caller, not verified) | ${sha ? `\`${sha}\`` : 'not given'} |`,
    '',
  ].join('\n')
  console.log(report)
  for (const [error, { length }] of errors) console.log(`${length} failed: ${error}`)
  if (page) appendFileSync(page, `${report}\n`)
  process.exitCode = times.length === expected ? 0 : 1
}

if (process.argv[1] && import.meta.filename === realpathSync(process.argv[1])) await main(process.argv.slice(2))
