import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import test from 'node:test'
import { load } from 'js-yaml'
import { applyReleaseEnvironment, notifyReleaseEnvironment } from './release-environment.mjs'

const receipt = (stage) => Response.json({ stage, mstageVersion: 'verified-1' })

test('each deployment stage submits its original ref with a stage-bound token', async () => {
  for (const [stage, host, ref] of [
    ['dev', 'backoffice.dev.boxlite.ai', '#72'],
    ['stage', 'backoffice.stage.boxlite.ai', 'a'.repeat(40)],
    ['stage', 'backoffice.stage.boxlite.ai', 'v1.2.3'],
    ['prod', 'backoffice.boxlite.ai', 'v1.2.3'],
  ]) {
    const result = await applyReleaseEnvironment(stage, ref, async (audience) => {
      assert.equal(audience, 'urn:boxlite:backoffice:' + stage + ':environment-release')
      return 'signed'
    }, { request: async (url, init) => {
      assert.equal(url, 'https://' + host + '/api/admin/v1/environment/release')
      assert.equal(init.method, 'POST')
      assert.equal(init.redirect, 'manual')
      assert.deepEqual(init.headers, { Authorization: 'Bearer signed', 'Content-Type': 'application/json' })
      assert.deepEqual(JSON.parse(init.body), { ref })
      return receipt(stage)
    } })
    assert.deepEqual(result, { attempts: 1, version: 'verified-1' })
  }
})

test('a verified prepared environment needs no replay', async () => {
  const result = await applyReleaseEnvironment('stage', '#72', () => 'signed', {
    request: () => Response.json({ extraMetadata: 'ignored', stage: 'stage', mstageVersion: 'existing' }),
    wait: assert.fail,
  })
  assert.deepEqual(result, { attempts: 1, version: 'existing' })
})

test('a lost response body and a gateway timeout replay one identity until the receipt is read', async (t) => {
  const requests = []
  const server = createServer(async (req, res) => {
    let body = ''
    for await (const chunk of req) body += chunk
    requests.push([req.headers.authorization, body])
    if (requests.length === 1) {
      res.writeHead(200, { 'Content-Type': 'application/json' })
      res.write('{')
    } else if (requests.length === 2) res.writeHead(504).end()
    else res.end(JSON.stringify({ stage: 'dev', mstageVersion: 'replayed-1' }))
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => { server.closeAllConnections(); server.close() })
  const backoffs = []
  let tokens = 0
  const result = await applyReleaseEnvironment('dev', 'v1.2.3', () => 'token-' + ++tokens, {
    request: (_, init) => fetch('http://127.0.0.1:' + server.address().port, init),
    wait: async ms => backoffs.push(ms), timeoutMs: 500,
  })
  assert.deepEqual(result, { attempts: 3, version: 'replayed-1' })
  assert.equal(tokens, 1)
  assert.deepEqual(requests, Array(3).fill(['Bearer token-1', '{"ref":"v1.2.3"}']))
  assert.deepEqual(backoffs, [1000, 2000])
})

test('three extra attempts are allowed only for timeouts', async () => {
  let requests = 0
  const backoffs = []
  const result = await applyReleaseEnvironment('prod', 'v1.2.3', () => 'token', {
    request: async () => { requests++; return new Response(null, { status: 504 }) },
    wait: async ms => backoffs.push(ms),
  })
  assert.equal(requests, 4)
  assert.deepEqual(backoffs, [1000, 2000, 4000])
  assert.deepEqual(result, { attempts: 4, reason: 'HTTP 504 (write outcome unknown)' })

  for (const [status, body, expected] of [
    [400, { code: 'invalid_environment_request' }, 'HTTP 400 invalid_environment_request'],
    [401, {}, 'HTTP 401'], [403, {}, 'HTTP 403'],
    [404, { code: 'environment_application_not_found' }, 'HTTP 404 environment_application_not_found'],
    [409, { code: 'environment_set_unverified' }, 'HTTP 409 environment_set_unverified (write outcome unknown)'],
    [409, { code: 'environment_set_conflict' }, 'HTTP 409 environment_set_conflict'],
    [503, { code: 'secret-body' }, 'HTTP 503'], [302, {}, 'HTTP 302'],
    [200, {}, 'Invalid success receipt (write outcome unknown)'],
    [200, { stage: 'dev', mstageVersion: 'foreign' }, 'Invalid success receipt (write outcome unknown)'],
  ]) {
    const failed = await applyReleaseEnvironment('prod', 'v1.2.3', () => 'token', {
      request: () => Response.json(body, { status }), wait: assert.fail,
    })
    assert.deepEqual(failed, { attempts: 1, reason: expected })
  }
  for (const code of ['ETIMEDOUT', 'ECONNREFUSED']) {
    let calls = 0
    const result = await applyReleaseEnvironment('dev', 'v1.2.3', () => 'token', {
      request: () => {
        calls++
        throw new TypeError('fetch failed', { cause: Object.assign(new Error(), { code }) })
      }, wait: async () => {},
    })
    assert.equal(calls, code === 'ETIMEDOUT' ? 4 : 1)
    assert.equal(result.attempts, calls)
  }
  for (const body of ['', '{']) {
    const malformed = await applyReleaseEnvironment('dev', 'v1.2.3', () => 'token', {
      request: () => new Response(body), wait: assert.fail,
    })
    assert.deepEqual(malformed, { attempts: 1, reason: 'Response unavailable or invalid (write outcome unknown)' })
  }
  for (const [stage, ref] of [['prod', '#72'], ['prod', 'a'.repeat(40)], ['dev', '#0'],
    ['stage', '#01'], ['dev', '#5\n'], ['dev', 'a'.repeat(39)], ['dev', 'v1.2.3 '],
    ['stage', '#' + '1'.repeat(100)], ['unknown', 'v1.2.3']]) {
    let tokens = 0
    const invalid = await applyReleaseEnvironment(stage, ref, () => { tokens++; return 'token' }, { request: assert.fail })
    assert.equal(tokens, 0)
    assert.equal(invalid.attempts, 0)
  }
  const denied = await applyReleaseEnvironment('dev', 'v1.2.3', () => { throw Error('private token URL') }, { request: assert.fail })
  assert.equal(denied.attempts, 0)
  assert.doesNotMatch(denied.reason, /private token URL/)
})

test('preview and apply prepare the stage once, before the deployment reads env', () => {
  const { jobs, concurrency } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  assert.equal(concurrency.group, 'mdeploy-all-${{ inputs.stage }}')
  for (const job of ['plan', 'deploy']) {
    const { steps, environment } = jobs[job]
    assert.equal(environment, '${{ inputs.stage }}')
    const apply = steps.find(step => step.id === 'release_env')
    assert.ok(apply, job + ' must prepare the environment')
    const notice = steps[steps.indexOf(apply) + 1]
    const deployment = steps.find(step => step.uses === './.github/actions/mdeploy')
    assert.ok(steps.indexOf(apply) < steps.indexOf(deployment))
    assert.equal(apply.env.REF, '${{ inputs.ref || github.sha }}')
    assert.equal(notice.env.REF, apply.env.REF)
    assert.equal(notice.if, "${{ !cancelled() && steps.release_env.outcome == 'failure' }}")
    assert.ok(apply['continue-on-error'] && notice['continue-on-error'])
    const selected = new Function('github', 'needs', 'inputs', 'return Boolean(' + apply.if + ')')
    for (const delegated of [true, false]) {
      for (const doApply of [true, false]) {
        for (const component of job === 'plan' ? ['api', 'runner', 'release'] : [undefined]) {
          const inputs = { apply: doApply, release_sha: delegated ? 'verified' : '' }
          const needs = { resolve: { outputs: { version: component === 'release' ? 'v1.2.3' : '' } } }
          assert.equal(selected({ job }, needs, inputs), job === 'deploy' || component === 'release')
        }
      }
    }
    if (job === 'plan') assert.ok(steps.indexOf(steps.find(s => s.name?.startsWith('Verify dev acceptance'))) < steps.indexOf(apply))
  }
})

test('protected stages must be confirmed before env can be written', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  for (const { steps } of [jobs.plan, jobs.deploy]) {
    const check = steps.find(step => step.id === 'confirm_env')
    const apply = steps.find(step => step.id === 'release_env')
    assert.equal(check.if, apply.if)
    assert.equal(steps.indexOf(check) + 1, steps.indexOf(apply))
    assert.ok(!check['continue-on-error'])
    for (const [declaration, confirmed, allowed] of [
      [{ prod: { protect: true } }, 'false', false], [{ prod: { protect: true } }, 'true', true],
      [{ prod: { protect: false } }, 'false', true], [{ prod: {} }, 'false', true], [{}, 'true', false],
    ]) {
      const { status } = spawnSync('bash', ['-c', check.run], {
        env: { ...process.env, STAGE: 'prod', STAGE_CONFIG: JSON.stringify(declaration), CONFIRMED: confirmed },
      })
      assert.equal(status, allowed ? 0 : 1)
    }
  }
})

test('a terminal failure reports the ref and isolates Slack delivery errors', async () => {
  let sends = 0
  await assert.rejects(notifyReleaseEnvironment({ STAGE: 'prod', REF: 'v1.2.3', OPERATION: 'preview', ATTEMPTS: '4',
    REASON: 'HTTP 504 (write outcome unknown)', SLACK_WEBHOOK_URL: 'fixture', GITHUB_RUN_ID: '123',
    GITHUB_REPOSITORY: 'boxlite-ai/boxlite', GITHUB_SERVER_URL: 'https://github.com' }, async (url, payload) => {
    sends++
    assert.equal(url, 'fixture')
    for (const part of ['prod', 'v1.2.3', '504', 'attempts: 4', 'Continuing preview with the latest mstage', '/actions/runs/123'])
      assert.ok(payload.text.includes(part))
    throw Error('Slack offline')
  }), /Slack offline/)
  assert.equal(sends, 1)
})
