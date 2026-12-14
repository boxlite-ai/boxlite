import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import test from 'node:test'
import { load } from 'js-yaml'
import { applyReleaseEnvironment, notifyReleaseEnvironment } from './release-environment.mjs'

const adminApiUrl = 'https://receiver.invalid/api/admin'
const releaseRoute = 'v1/environment/release'
const receipt = (stage) => Response.json({ stage, mstageVersion: 'verified-1' })

test('the configured Backoffice admin API base selects the receiver and the stage binds the token', async () => {
  for (const [stage, adminApiUrl, ref] of [
    ['dev', 'https://first.invalid/api/admin', '#72'],
    ['stage', 'https://second.invalid:8443/api/admin/', 'a'.repeat(40)],
    ['stage', 'https://replacement.invalid/alternate/admin', 'v1.2.3'],
    ['prod', 'https://third.invalid/api/admin', 'v1.2.3'],
  ]) {
    let destination
    const result = await applyReleaseEnvironment(stage, ref, async (audience) => {
      assert.equal(audience, 'urn:boxlite:backoffice:' + stage + ':environment-release')
      return 'signed'
    }, { adminApiUrl, request: async (url, init) => {
      destination = url
      assert.equal(init.method, 'POST')
      assert.equal(init.redirect, 'manual')
      assert.deepEqual(init.headers, { Authorization: 'Bearer signed' })
      assert.equal(init.body, undefined)
      return receipt(stage)
    } })
    assert.equal(destination, adminApiUrl.replace(/\/$/, '') + '/' + releaseRoute)
    assert.deepEqual(result, { attempts: 1, version: 'verified-1' })
  }
})

test('an absent or invalid admin API base stops before token issuance or any request', async () => {
  for (const value of [undefined, '', 'invalid', 'http://receiver.invalid/api/admin', 'https://receiver.invalid',
    'https://user:pass@receiver.invalid/api/admin', adminApiUrl + '?query', adminApiUrl + '#fragment', adminApiUrl + '?', adminApiUrl + '#']) {
    let tokens = 0, requests = 0
    const result = await applyReleaseEnvironment('dev', '#72', () => { tokens++; return 'signed' }, {
      adminApiUrl: value, request: () => { requests++; return receipt('dev') },
    })
    assert.equal(tokens, 0)
    assert.equal(requests, 0)
    assert.equal(result.attempts, 0)
    assert.match(result.reason, /BACKOFFICE_ADMIN_API_URL/)
    assert.doesNotMatch(result.reason, /user:pass|receiver\.invalid/)
  }
})

test('a verified prepared environment needs no replay', async () => {
  const result = await applyReleaseEnvironment('stage', '#72', () => 'signed', {
    adminApiUrl, request: () => Response.json({ extraMetadata: 'ignored', stage: 'stage', mstageVersion: 'existing' }),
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
    adminApiUrl, request: (url, init) => fetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname + new URL(url).search, init),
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
      adminApiUrl, request: (url, init) => fetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname, init),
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

for (const status of [404, 409]) {
  test('HTTP ' + status + ' with a stalled error body is terminal after one POST', async t => {
    let calls = 0
    const server = createServer((_req, res) => {
      calls++
      res.writeHead(status, { 'Content-Type': 'application/json' })
      res.write('{')
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    t.after(() => { server.closeAllConnections(); server.close() })
    const result = await applyReleaseEnvironment('dev', '#123', () => 'signed', {
      adminApiUrl, timeoutMs: 200, wait: async () => {},
      request: (url, init) => fetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname, init),
    })
    assert.equal(calls, 1)
    assert.equal(result.attempts, 1)
    assert.match(result.reason, new RegExp('^HTTP ' + status + '(?: |$)'))
  })
}

test('commit and PR callbacks require successful builds and final deployment approval', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  const expr = value => value.replace(/^\$\{\{\s*|\s*\}\}$/g, '')
  for (const plan of ['failure', 'cancelled', 'skipped', 'success']) for (const approved of [true, false]) {
    const needs = Object.fromEntries(Object.keys(jobs).map(id => [id, { result: 'success', outputs: { version: '' } }]))
    needs.plan.result = plan
    const eligible = []
    for (const [id, job] of Object.entries(jobs)) {
      const callback = job.steps?.find(step => step.id === 'release_env')
      if (!callback || (id === 'deploy' && !approved)) continue
      const github = { ref: 'refs/heads/main', job: id }
      const inputs = { stage: 'dev' }
      const vars = { BOXLITE_MSTAGE_BOXLITE_APP_CONFIG: JSON.stringify({ dev: { home: 'gcp' } }) }
      const evaluate = code => new Function('needs', 'github', 'inputs', 'cancelled', 'failure', 'vars', 'fromJSON', 'return (' + expr(code) + ')')(
        needs, github, inputs, () => plan === 'cancelled', () => false, vars, JSON.parse)
      if (evaluate(job.if) && (!callback.if || evaluate(callback.if))) eligible.push(id)
    }
    assert.deepEqual(eligible, plan === 'success' && approved ? ['deploy'] : [], plan + '/approved=' + approved)
  }
})

test('three extra attempts are allowed only for timeouts', async () => {
  let requests = 0
  const backoffs = []
  const result = await applyReleaseEnvironment('prod', 'v1.2.3', () => 'token', {
    adminApiUrl, request: async () => { requests++; return new Response(null, { status: 504 }) },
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
      adminApiUrl, request: () => Response.json(body, { status }), wait: assert.fail,
    })
    assert.deepEqual(failed, { attempts: 1, reason: expected })
  }
  for (const code of ['ETIMEDOUT', 'ECONNREFUSED']) {
    let calls = 0
    const result = await applyReleaseEnvironment('dev', 'v1.2.3', () => 'token', {
      adminApiUrl, request: () => {
        calls++
        throw new TypeError('fetch failed', { cause: Object.assign(new Error(), { code }) })
      }, wait: async () => {},
    })
    assert.equal(calls, code === 'ETIMEDOUT' ? 4 : 1)
    assert.equal(result.attempts, calls)
  }
  for (const body of ['', '{']) {
    const malformed = await applyReleaseEnvironment('dev', 'v1.2.3', () => 'token', {
      adminApiUrl, request: () => new Response(body), wait: assert.fail,
    })
    assert.deepEqual(malformed, { attempts: 1, reason: 'Response unavailable or invalid (write outcome unknown)' })
  }
  for (const [stage, ref] of [['prod', '#72'], ['prod', 'a'.repeat(40)], ['dev', '#0'],
    ['stage', '#01'], ['dev', '#5\n'], ['dev', 'a'.repeat(39)], ['dev', 'v1.2.3 '],
    ['stage', '#' + '1'.repeat(100)], ['unknown', 'v1.2.3']]) {
    let tokens = 0
    const invalid = await applyReleaseEnvironment(stage, ref, () => { tokens++; return 'token' }, { adminApiUrl, request: assert.fail })
    assert.equal(tokens, 0)
    assert.equal(invalid.attempts, 0)
  }
  const denied = await applyReleaseEnvironment('dev', 'v1.2.3', () => { throw Error('private token URL') }, { adminApiUrl, request: assert.fail })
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
  let destination
  t.mock.method(globalThis, 'fetch', (url, init) => {
    destination = url
    return originalFetch('http://127.0.0.1:' + server.address().port + new URL(url).pathname + new URL(url).search, init)
  })
  const { createRequire } = await import('node:module')
  const { fileURLToPath } = await import('node:url')
  for (const [delegated, version] of [[false, ''], [false, 'v0.16.1'], [true, 'v0.16.1']]) {
    for (const apply of [false, true]) {
      const selector = version || '#123'
      const job = version ? jobs.plan : jobs.deploy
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
      const binding = callback.env.BACKOFFICE_ADMIN_API_URL
      assert.equal(binding, '${{ vars.BACKOFFICE_ADMIN_API_URL }}')
      const configured = 'https://receiver-' + jobsById.size + '.invalid/api/admin'
      const urlAst = new Parser(new Lexer(binding.slice(3, -2)).lex().tokens, ['vars'], []).parse()
      const env = { STAGE: 'dev', REF: selector, GITHUB_WORKSPACE: fileURLToPath(new URL('../../../', import.meta.url)),
        BACKOFFICE_ADMIN_API_URL: new Evaluator(urlAst, dict({ vars: { BACKOFFICE_ADMIN_API_URL: configured } })).evaluate().coerceString() }
      const outputs = {}
      const execute = new Function('require', 'process', 'core', 'return (async () => {' + callback.with.script + '})()')
      await execute(createRequire(import.meta.url), { env }, {
        getIDToken: audience => { assert.equal(audience, 'urn:boxlite:backoffice:dev:environment-release'); return token },
        setFailed: assert.fail, setOutput: (key, value) => { outputs[key] = value },
      })
      assert.equal(destination, configured + '/' + releaseRoute)
      assert.deepEqual(outputs, { version: 'V2' })
      assert.deepEqual(requests.at(-1), [recorded, 'POST', '/api/admin/v1/environment/release', undefined, 0])
      const deploy = (version ? jobs.plan : jobs.deploy).steps.find(step => step.uses === './.github/actions/mdeploy')
      assert.equal(deploy.with['mstage-version'], '${{ steps.release_env.outputs.version }}')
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
  for (const job of [jobs.deploy, jobs.plan]) {
    const notice = job.steps.find(step => step.name === 'Notify Slack of an unverified environment')
    assert.equal(notice['continue-on-error'], true)
    assert.equal(notice.env.SLACK_WEBHOOK_URL, route)
  }
  assert.ok(jobs.deploy.needs.includes('plan'))
})

test('protected stages must be confirmed before env can be written', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  for (const { steps } of [jobs.deploy, jobs.plan]) {
    const check = steps.find(step => step.id === 'confirm_env')
    const apply = steps.find(step => step.id === 'release_env')
    assert.equal(check.if, undefined)
    assert.ok(steps.indexOf(check) < steps.indexOf(apply))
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

test('both clouds accept scoped deployments and reject unknown components before stage preparation', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  const planSteps = jobs.plan.steps
  const cli = planSteps.findIndex(step => step.name === 'Check component deployment support')
  assert.ok(cli >= 0 && cli < planSteps.findIndex(step => step.id === 'release_env'))
  assert.equal(planSteps[cli]['working-directory'], 'candidate-source/apps/infra')
  assert.ok(jobs.deploy.steps.findIndex(step => step.id === 'release_env') < jobs.deploy.steps.findIndex(step => step.with?.path === 'candidate-source'))
  for (const { steps } of [jobs.deploy, jobs.plan]) {
    const guard = steps.find(step => step.id === 'confirm_env')
    assert.ok(steps.indexOf(guard) < steps.findIndex(step => step.id === 'release_env'))
    for (const home of ['aws', 'gcp']) {
      for (const components of ['api', 'runner', 'api+runner', 'unknown']) {
        const { status } = spawnSync('bash', ['-c', guard.run], { env: { ...process.env, STAGE: 'dev',
          STAGE_CONFIG: JSON.stringify({ dev: { home } }), CONFIRMED: 'true', COMPONENTS: components } })
        assert.equal(status === 0, components !== 'unknown', home + '/' + components)
      }
    }
  }
})

test('only GCP stages call Backoffice for approved builds and stable releases', () => {
  const { jobs } = load(readFileSync(new URL('../../../.github/workflows/mdeploy-all.yml', import.meta.url)))
  for (const job of ['deploy', 'plan']) {
    const callback = jobs[job].steps.find(step => step.id === 'release_env')
    const evaluate = new Function('github', 'needs', 'inputs', 'vars', 'fromJSON', 'return (' + callback.if + ')')
    const vars = { BOXLITE_MSTAGE_BOXLITE_APP_CONFIG: JSON.stringify({ east: { home: 'aws' }, west: { home: 'gcp' } }) }
    const needs = { resolve: { outputs: { version: job === 'plan' ? 'v1.2.3' : '' } } }
    for (const stage of ['east', 'west']) {
      assert.equal(evaluate({ job }, needs, { stage }, vars, JSON.parse), stage === 'west', job + '/' + stage)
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
