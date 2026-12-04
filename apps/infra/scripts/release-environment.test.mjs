import assert from 'node:assert/strict'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import test from 'node:test'
import { load } from 'js-yaml'
import { applyReleaseEnvironment, notifyReleaseEnvironment } from './release-environment.mjs'

const receipt = (stage) => Response.json({ stage, mstageVersion: 'verified-1' })

test('dev and prod submit the release tag to their own Backoffice with a stage-bound token', async () => {
  for (const [stage, host] of [['dev', 'backoffice.dev.boxlite.ai'], ['prod', 'backoffice.boxlite.ai']]) {
    const result = await applyReleaseEnvironment(stage, 'v1.2.3', async (audience) => {
      assert.equal(audience, 'urn:boxlite:backoffice:' + stage + ':environment-release')
      return 'signed'
    }, { request: async (url, init) => {
      assert.equal(url, 'https://' + host + '/api/admin/v1/environment/release')
      assert.equal(init.method, 'POST')
      assert.equal(init.redirect, 'manual')
      assert.deepEqual(init.headers, { Authorization: 'Bearer signed', 'Content-Type': 'application/json' })
      assert.deepEqual(JSON.parse(init.body), { ref: 'v1.2.3' })
      return receipt(stage)
    } })
    assert.deepEqual(result, { attempts: 1, version: 'verified-1' })
  }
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
  for (const [stage, tag, attempts] of [['stage', 'v1.2.3', 0], ['prod', 'main', 0], ['dev', 'v1.2.3', 0]]) {
    const failed = await applyReleaseEnvironment(stage, tag, () => { throw Error('private token URL') }, { request: assert.fail })
    assert.equal(failed.attempts, attempts)
    assert.doesNotMatch(failed.reason, /private token URL/)
  }
})

test('only an actual delegated release applies configuration, with Slack failure isolated from deploy', async () => {
  const workflow = (name) => load(readFileSync(new URL('../../../.github/workflows/' + name + '.yml', import.meta.url)))
  const rollout = workflow('mdeploy-all')
  const jobs = workflow('mbuild-release').jobs
  const steps = rollout.jobs.plan.steps
  const apply = steps.find(step => step.id === 'release_env')
  const notice = steps[steps.indexOf(apply) + 1]
  const deploy = steps[steps.indexOf(notice) + 1]
  assert.equal(rollout.on.workflow_dispatch.inputs.release_sha, undefined)
  assert.equal(rollout.jobs.plan.environment, '${{ inputs.stage }}')
  assert.ok(steps.indexOf(steps.find(s => s.name?.startsWith('Verify dev acceptance'))) < steps.indexOf(apply))
  for (const stage of ['dev', 'prod']) {
    assert.equal(jobs[stage].with.release_sha, '${{ needs.resolve.outputs.sha }}')
    const selected = new Function('inputs', 'matrix', 'return Boolean(' + apply.if + ')')
    for (const [release_sha, doApply, component, expected] of [
      ['abc', true, 'release', true], ['', true, 'release', false],
      ['abc', false, 'release', false], ['abc', true, 'api', false],
    ]) assert.equal(selected({ release_sha, apply: doApply, stage }, { component }), expected)
  }
  assert.equal(notice.if, "${{ !cancelled() && steps.release_env.outcome == 'failure' }}")
  assert.equal(notice.env.SLACK_WEBHOOK_URL, '${{ secrets.SLACK_WEBHOOK_URL }}')
  assert.equal(deploy.uses, './.github/actions/mdeploy')
  assert.ok(apply['continue-on-error'] && notice['continue-on-error'])
  let sends = 0
  await assert.rejects(notifyReleaseEnvironment({ STAGE: 'prod', TAG: 'v1.2.3', ATTEMPTS: '4',
    REASON: 'HTTP 504 (write outcome unknown)', SLACK_WEBHOOK_URL: 'fixture', GITHUB_RUN_ID: '123',
    GITHUB_REPOSITORY: 'boxlite-ai/boxlite', GITHUB_SERVER_URL: 'https://github.com' }, async (url, payload) => {
    sends++
    assert.equal(url, 'fixture')
    for (const part of ['prod', 'v1.2.3', '504', 'attempts: 4', 'latest mstage', '/actions/runs/123'])
      assert.ok(payload.text.includes(part))
    throw Error('Slack offline')
  }), /Slack offline/)
  assert.equal(sends, 1)
})
