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
      assert.deepEqual(init.headers, { Authorization: 'Bearer signed' })
      assert.equal(init.body, undefined)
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
    requests.push([req.method, req.url, req.headers.authorization, req.headers['content-type'], Buffer.byteLength(body)])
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
    request: (url, init) => fetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname + new URL(url).search, init),
    wait: async ms => backoffs.push(ms), timeoutMs: 500,
  })
  assert.deepEqual(result, { attempts: 3, version: 'replayed-1' })
  assert.equal(tokens, 1)
  assert.deepEqual(requests, Array(3).fill(['POST', '/api/admin/v1/environment/release', 'Bearer token-1', undefined, 0]))
  assert.deepEqual(backoffs, [1000, 2000])
})

test('terminal HTTP failures use latest and attempt a single advisory, including when Slack fails', async t => {
  let scenario, requests = 0
  const server = createServer((req, res) => {
    requests++
    assert.equal(req.url, '/api/admin/v1/environment/release')
    if (scenario === 'timeout') return
    res.writeHead(scenario).end(JSON.stringify({ code: scenario === 409 ? 'environment_set_unverified' : 'environment_application_not_found' }))
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => { server.closeAllConnections(); server.close() })
  for (scenario of [404, 409, 504, 'timeout']) {
    requests = 0
    let tokens = 0, alerts = 0
    const result = await applyReleaseEnvironment('stage', '#123', () => 'token-' + ++tokens, {
      request: (url, init) => fetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname, init),
      wait: async () => {}, timeoutMs: 100,
    })
    assert.equal(requests, scenario === 404 || scenario === 409 ? 1 : 4)
    assert.equal(result.attempts, requests)
    assert.equal(tokens, 1)
    assert.equal(result.version, undefined)
    assert.equal(result.reason.includes('write outcome unknown'), scenario !== 404)
    await assert.rejects(notifyReleaseEnvironment({ REASON: result.reason, OPERATION: 'preview' }, async (_url, message) => {
      alerts++
      assert.match(message.text, /latest mstage/)
      throw Error('Slack offline')
    }), /Slack offline/)
    assert.equal(alerts, 1)
  }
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

test('direct and reusable preview/apply callbacks use the resolved job identity and receipt', async t => {
  const { jobs, concurrency } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  const sha = 'a'.repeat(40)
  const { Evaluator, Lexer, Parser, data } = await import('@actions/expressions')
  const dict = obj => new data.Dictionary(...Object.entries(obj).map(([key, v]) =>
    ({ key, value: typeof v === 'object' ? dict(v) : new data.StringData(v) })))
  assert.equal(concurrency.group, 'mdeploy-all-${{ inputs.stage }}')
  // Execute the checked-in github-script entry point against an HTTP receiver
  // that looks up the signed job ID, as Backoffice does.
  const jobsById = new Map(), requests = []
  const server = createServer(async (req, res) => {
    const job = jobsById.get(req.headers.authorization?.slice(7))
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    requests.push([job, req.method, req.url, req.headers['content-type'], Buffer.concat(chunks).length])
    res.end(JSON.stringify({ stage: 'dev', outcome: 'already_set', mstageVersion: 'V2' }))
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => { server.closeAllConnections(); server.close() })
  const originalFetch = globalThis.fetch
  t.mock.method(globalThis, 'fetch', (url, init) => originalFetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname + new URL(url).search, init))
  const { createRequire } = await import('node:module')
  const { fileURLToPath } = await import('node:url')
  for (const [delegated, version] of [[false, ''], [false, 'v0.16.1'], [true, 'v0.16.1']]) {
    for (const apply of [false, true]) {
      const selector = version || '#123'
      const job = version ? jobs.plan : jobs.prepare
      const context = { needs: { resolve: { outputs: { stage: 'dev', selector, infra_sha: sha } } },
        inputs: { stage: 'dev' }, matrix: { component: version ? 'release' : 'api' } }
      const ast = new Parser(new Lexer(job.name.slice(3, -2)).lex().tokens, Object.keys(context), []).parse()
      const name = new Evaluator(ast, dict(context)).evaluate().coerceString()
      const recorded = (delegated ? 'Deploy dev / ' : '') + name
      assert.equal(name, 'mstage release env v1 | dev | ' + selector + ' | ' + sha)
      const token = 'fixture-' + jobsById.size
      jobsById.set(token, recorded)
      const callback = job.steps.find(step => step.id === 'release_env')
      assert.equal(callback.env.REF, '${{ needs.resolve.outputs.selector }}')
      assert.equal(job.environment, '${{ inputs.stage }}')
      assert.ok(job.steps.slice(0, job.steps.indexOf(callback)).some(step => step.with?.ref === '${{ github.sha }}'))
      const env = { STAGE: 'dev', REF: selector, GITHUB_WORKSPACE: fileURLToPath(new URL('../../../', import.meta.url)) }
      const outputs = {}
      const execute = new Function('require', 'process', 'core', 'return (async () => {' + callback.with.script + '})()')
      await execute(createRequire(import.meta.url), { env }, {
        getIDToken: audience => { assert.equal(audience, 'urn:boxlite:backoffice:dev:environment-release'); return token },
        setFailed: assert.fail, setOutput: (key, value) => { outputs[key] = value },
      })
      assert.deepEqual(outputs, { version: 'V2' })
      assert.deepEqual(requests.at(-1), [recorded, 'POST', '/api/admin/v1/environment/release', undefined, 0])
      const deploy = (version ? jobs.plan : jobs.deploy).steps.find(step => step.uses === './.github/actions/mdeploy')
      assert.equal(deploy.with['mstage-version'], version ? '${{ steps.release_env.outputs.version }}' : '${{ needs.prepare.outputs.version }}')
      assert.equal(deploy.with.apply, '${{ inputs.apply }}')
      assert.equal(callback.if.includes('inputs.apply'), false, String(apply))
      assert.equal(callback.if.includes('inputs.release_sha'), false)
    }
  }
  const route = jobs.plan.steps.find(step => step.name === 'Notify Slack of an unverified environment').env.SLACK_WEBHOOK_URL
  assert.equal(route, "${{ case(inputs.release_sha != '' || inputs.stage == 'prod', secrets.SLACK_WEBHOOK_URL, secrets.SLACK_DEV_DEPLOYMENT_WEBHOOK_URL) }}")
  const { caseFunc } = await import('@actions/expressions/funcs/case')
  const routeAst = new Parser(new Lexer(route.slice(3, -2)).lex().tokens, ['inputs', 'secrets'], [caseFunc]).parse()
  for (const stage of ['dev', 'stage', 'prod']) for (const release_sha of ['', sha]) {
    for (const prod of ['', 'release-channel']) for (const dev of ['', 'dev-channel']) {
      const context = { inputs: { stage, release_sha }, secrets: { SLACK_WEBHOOK_URL: prod, SLACK_DEV_DEPLOYMENT_WEBHOOK_URL: dev } }
      const actual = new Evaluator(routeAst, dict(context), new Map([['case', caseFunc]])).evaluate().coerceString()
      assert.equal(actual, release_sha || stage === 'prod' ? prod : dev)
    }
  }
  for (const job of [jobs.prepare, jobs.plan]) {
    const notice = job.steps.find(step => step.name === 'Notify Slack of an unverified environment')
    assert.equal(notice['continue-on-error'], true)
    assert.equal(notice.env.SLACK_WEBHOOK_URL, route)
  }
  assert.ok(jobs.plan.needs.includes('prepare'))
  assert.equal(jobs.prepare.outputs.version, '${{ steps.release_env.outputs.version }}')
})

test('protected stages must be confirmed before env can be written', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  for (const { steps } of [jobs.prepare, jobs.plan]) {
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
        env: { ...process.env, STAGE: 'prod', STAGE_CONFIG: JSON.stringify(declaration), COMPONENTS: 'api+runner', CONFIRMED: confirmed },
      })
      assert.equal(status, allowed ? 0 : 1)
    }
  }
})

test('an unsupported single component cannot reach either stage callback', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  for (const { steps } of [jobs.prepare, jobs.plan]) {
    const guard = steps.find(step => step.id === 'confirm_env')
    assert.ok(steps.indexOf(guard) < steps.findIndex(step => step.id === 'release_env'))
    for (const home of ['aws', 'gcp']) {
      for (const components of ['api', 'runner', 'api+runner', 'unknown']) {
        const { status } = spawnSync('bash', ['-c', guard.run], { env: { ...process.env, STAGE: 'dev',
          STAGE_CONFIG: JSON.stringify({ dev: { home } }), CONFIRMED: 'true', COMPONENTS: components } })
        assert.equal(status === 0, components === 'api+runner' || (home === 'gcp' && components !== 'unknown'), home + '/' + components)
      }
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
