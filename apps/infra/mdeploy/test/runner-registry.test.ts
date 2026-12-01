import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import https from 'node:https'
import type { AddressInfo } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { text } from 'node:stream/consumers'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const command = fileURLToPath(new URL('../../scripts/resolve-gcp-runner-registry.mjs', import.meta.url))
const first = { instanceId: '9999999999999999991', name: 'first', token: 'synthetic-first' }
const second = { instanceId: '9999999999999999992', name: 'second', token: 'synthetic-second' }
const firstUUID = '11111111-1111-4111-8111-111111111111'
const secondUUID = '22222222-2222-4222-8222-222222222222'

test('registry command pairs each signed-in Runner with its GCE instance and publishes only complete mappings', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'runner-registry-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const key = join(dir, 'key.pem')
  const cert = join(dir, 'cert.pem')
  execFileSync(
    'openssl',
    [
      'req',
      '-x509',
      '-newkey',
      'rsa:2048',
      '-nodes',
      '-days',
      '1',
      '-subj',
      '/CN=localhost',
      '-addext',
      'subjectAltName=IP:127.0.0.1',
      '-keyout',
      key,
      '-out',
      cert,
    ],
    { stdio: 'ignore' },
  )
  const rows = new Map([
    [first.token, { id: firstUUID, name: first.name, apiVersion: '2' }],
    [second.token, { id: secondUUID, name: second.name, apiVersion: '2' }],
  ])
  let retry = true
  let redirectedRequests = 0
  const server = https.createServer({ key: readFileSync(key), cert: readFileSync(cert) }, (req, res) => {
    if (req.url === '/unexpected') redirectedRequests++
    assert.equal(req.method, 'GET')
    if (req.url !== '/api/runners/me') return res.writeHead(404).end()
    const token = req.headers.authorization?.replace(/^Bearer /, '') ?? ''
    if (token === 'malformed') return res.end('synthetic-sensitive-response')
    if (token === 'redirect') return res.writeHead(307, { location: '/unexpected' }).end()
    if (retry) {
      retry = false
      return res.writeHead(503).end()
    }
    const row = rows.get(token)
    if (!row) return res.writeHead(403).end(token)
    res.end(JSON.stringify({ ...row, apiKey: token }))
  })
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => new Promise<void>((resolve) => server.close(() => resolve())))
  const run = async (fleet: unknown[]) => {
    const api = `https://127.0.0.1:${(server.address() as AddressInfo).port}`
    const child = spawn(process.execPath, [command], {
      env: { ...process.env, NODE_EXTRA_CA_CERTS: cert, API_URL: api },
    })
    const status = new Promise((resolve) => child.once('close', resolve))
    child.stdin.end(JSON.stringify(fleet))
    const [stdout, stderr, code] = await Promise.all([text(child.stdout), text(child.stderr), status])
    assert.doesNotMatch(stdout + stderr, /synthetic-|apiKey/)
    return { stdout, stderr, code }
  }
  async function denied(fleet: unknown[], reason: RegExp) {
    const result = await run(fleet)
    assert.equal(result.code, 1)
    assert.equal(result.stdout, '')
    assert.match(result.stderr, reason)
  }
  const initial = await run([second, first])
  assert.equal(initial.code, 0, initial.stderr)
  assert.deepEqual(JSON.parse(initial.stdout), {
    gcp_iit: { [first.instanceId]: firstUUID, [second.instanceId]: secondUUID },
  })
  const replaced = await run([{ ...first, instanceId: '333' }])
  assert.equal(replaced.code, 0, replaced.stderr)
  assert.deepEqual(JSON.parse(replaced.stdout), { gcp_iit: { '333': firstUUID } })

  await denied([], /empty/)
  await denied([{ ...first, instanceId: Number(first.instanceId) }], /Invalid GCE/)
  await denied([first, first], /Duplicate GCE/)
  await denied([first, { ...second, token: first.token }], /Unexpected registered identity/)
  await denied([first, { ...second, token: 'synthetic-invalid' }], /403/)
  await denied([{ ...first, token: 'malformed' }], /Invalid identity response for Runner first/)
  await denied([{ ...first, token: 'redirect' }], /307/)
  assert.equal(redirectedRequests, 0)
  rows.get(second.token)!.id = firstUUID
  await denied([first, second], /Duplicate registered UUID/)
  rows.get(second.token)!.id = 'invalid'
  await denied([first, second], /Unexpected registered identity/)
})
