import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { load } from 'js-yaml'
import { runnerArtifactFor } from '../mdeploy/stack/runner-binary.ts'
import { ReleasePipeline, releaseAssets, releaseReport, sendSlack, slackWebhook } from './release-pipeline.mjs'

const snapshot = JSON.parse(readFileSync(new URL('./fixtures/release-v0.13.1-assets.json', import.meta.url), 'utf8'))
const repo = 'boxlite-ai/boxlite'
const displayTitle = 'deploy dev · <@requested_by> · <!channel> & review'
const tag = snapshot.tag_name
const webhook = 'https://hooks.slack.com/services/Tfixture/Bfixture/private-fixture-token'
const root = new URL('../../../', import.meta.url)
const e2eWorkflow = load(readFileSync(new URL('.github/workflows/e2e-cloud.yml', root), 'utf8'))
const json = (value, status = 200) => new Response(JSON.stringify(value), { status })

const harness = (options = {}) => {
  const calls = [],
    logs = [],
    waits = []
  let now = 0,
    assetReads = 0
  const request = async (url, init) => {
    const req = new Request(url, init)
    const path = new URL(req.url).pathname + new URL(req.url).search
    const call = {
      path,
      method: req.method,
      headers: req.headers,
      redirect: init.redirect,
      body: init.body ? JSON.parse(init.body) : undefined,
    }
    calls.push(call)
    const overridden = options.respond?.(call)
    if (overridden) return overridden
    if (path.includes('/releases/tags/')) return json(snapshot)
    if (path.includes('/assets?')) return json(options.assets?.(++assetReads, path) ?? snapshot.assets)
    throw new Error('Unexpected test request: ' + path)
  }
  const client = new ReleasePipeline({
    repo,
    tag,
    token: 'fixture-token',
    request,
    timer: {
      now: () => now,
      wait: async (delay) => {
        waits.push(delay)
        now += options.advance ?? delay
      },
    },
    log: (message) => logs.push(message),
  })
  return { client, calls, logs, waits }
}

const cliHarness = (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'boxlite-release-cli-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const preload = join(directory, 'transport.mjs')
  writeFileSync(
    preload,
    [
      "import { appendFileSync } from 'node:fs'",
      'const responses = JSON.parse(process.env.RELEASE_TEST_RESPONSES)',
      'globalThis.fetch = async (url, init) => {',
      '  const address = new URL(url)',
      '  const body = init.body ? JSON.parse(init.body) : undefined',
      "  appendFileSync(process.env.RELEASE_TEST_REQUESTS, JSON.stringify({ url, method: init.method, body }) + '\\n')",
      "  if (address.hostname === 'hooks.slack.com') return new Response('ok', { status: Number(process.env.SLACK_TEST_STATUS || 200) })",
      "  if (address.pathname.endsWith('/actions/runs/10')) return Response.json({ id: 10, display_title: process.env.TEST_TITLE }, { status: Number(process.env.TITLE_TEST_STATUS || 200) })",
      "  if (address.hostname !== 'api.github.com') throw new Error('Unexpected test host')",
      '  const value = responses[address.pathname]',
      "  if (value === undefined) throw new Error('Unexpected test endpoint')",
      '  return Response.json(value)',
      '}',
    ].join('\n'),
  )
  const prefix = '/repos/' + repo
  const responses = {
    [prefix + '/releases/tags/' + tag]: snapshot,
    [prefix + '/releases/' + snapshot.id + '/assets']: snapshot.assets,
  }
  return (command, overrides = {}) => {
    const output = join(directory, 'output')
    const summary = join(directory, 'summary')
    const requests = join(directory, 'requests')
    for (const file of [output, summary, requests]) writeFileSync(file, '')
    const result = spawnSync(
      process.execPath,
      ['--import', preload, fileURLToPath(new URL('./release-pipeline.mjs', import.meta.url)), command],
      {
        encoding: 'utf8',
        timeout: 10_000,
        env: {
          ...process.env,
          GITHUB_REPOSITORY: repo,
          GITHUB_RUN_ID: '10',
          GITHUB_WORKFLOW: 'mbuild-release',
          GITHUB_ACTOR: 'github-actor',
          TEST_TITLE: displayTitle,
          GITHUB_OUTPUT: output,
          GITHUB_STEP_SUMMARY: summary,
          TAG: tag,
          GH_TOKEN: 'fixture-token',
          SLACK_WEBHOOK_URL: webhook,
          RELEASE_RESULTS: '{}',
          RELEASE_TEST_RESPONSES: JSON.stringify(responses),
          RELEASE_TEST_REQUESTS: requests,
          ...overrides,
        },
      },
    )
    return {
      ...result,
      output: readFileSync(output, 'utf8'),
      summary: readFileSync(summary, 'utf8'),
      requests: readFileSync(requests, 'utf8').trim().split('\n').filter(Boolean).map(JSON.parse),
    }
  }
}

const deploy = load(readFileSync(new URL('.github/workflows/mdeploy-all.yml', root), 'utf8'))

function deploymentExpressions(context, cancelled = false) {
  const values = JSON.parse(JSON.stringify(context), data.reviver)
  const functions = ['always', 'cancelled'].map(name => ({
    name, minArgs: 0, maxArgs: 0, call: () => new data.BooleanData(name === 'always' || cancelled),
  }))
  const extensions = new Map(functions.map(fn => [fn.name, fn]))
  const evaluate = source => {
    const tokens = new Lexer(source.replace(/^\$\{\{\s*|\s*\}\}$/g, '')).lex().tokens
    const ast = new Parser(tokens, Object.keys(context), functions).parse()
    return new Evaluator(ast, values, extensions).evaluate()
  }
  return {
    enabled: condition => !condition || evaluate(condition).value,
    render: value => value.replace(/\$\{\{(.*?)\}\}/gs, (_, source) => evaluate(source).coerceString()),
  }
}

function* deploymentCommands({ render, enabled }) {
  for (const job of [deploy.jobs.resolve, deploy.jobs['notify-deploy'], deploy.jobs.result]) {
    if (!enabled(job.if)) continue
    for (const step of job.steps) {
      const command = /^node apps\/infra\/scripts\/release-pipeline\.mjs (approval|result)$/.exec(step.run)?.[1]
      if (!command || !enabled(step.if)) continue
      const entries = Object.entries({ ...job.env, ...step.env })
      yield { command, env: Object.fromEntries(entries.map(([key, value]) => [key, render(value)])) }
    }
  }
}

test('Backoffice attribution takes one optional dispatch input and leaves reusable calls alone', () => {
  const inputs = deploy.on.workflow_dispatch.inputs
  assert.deepEqual(Object.keys(inputs).sort(), ['apply', 'components', 'confirm', 'ref', 'requested_by', 'stage'])
  assert.equal(inputs.requested_by.required, false)
  assert.equal(inputs.requested_by.type, 'string')
  assert.match(inputs.requested_by.description, /manual.*blank|blank.*manual/i)
  assert.equal(deploy.on.workflow_call.inputs.requested_by, undefined)
})

test('Backoffice titles identify only a named App, including previews', () => {
  const app = 'boxlite-backoffice-deployments[bot]'
  for (const [actor, requested_by, suffix] of [
    [app, 'demo', ' · @demo'], [app, 'test.user-1', ' · @test.user-1'],
    [app, undefined, ''], [app, '', ''], [app, ' ', ''], [app, '@demo', ''],
    [app, 'demo@example.invalid', ''], [app, 'demo\nextra', ''], [app, '<!channel>', ''],
    ['manual-user', 'demo', ''], ['boxlite-backoffice-deployments-v2[bot]', 'demo', ''],
  ]) {
    for (const apply of [true, false]) {
      const inputs = { stage: 'dev', components: 'api', ref: '#123', apply, requested_by }
      const { render } = deploymentExpressions({ github: { actor }, inputs })
      assert.equal(render(deploy['run-name']), (apply ? 'deploy' : 'preview') + ' dev · #123 · api' + suffix)
    }
  }
})

test('Backoffice approval and result steps send the GitHub title and a single plain-text actor', t => {
  const cli = cliHarness(t)
  const app = 'boxlite-backoffice-deployments[bot]'
  const release = load(readFileSync(new URL('.github/workflows/mbuild-release.yml', root), 'utf8'))
  const commit = ['Commit preparation approval', 'Commit deployment approval', 'Deployment result']
  const published = ['Release deployment approval', 'Deployment result']
  const named = 'Backoffice actor\ndemo'
  const native = 'GitHub actor\n' + app
  for (const [stage, actor, requested_by, expectedActor, phases, options = {}] of [
    ['dev', app, 'demo', named, commit],
    ['dev', app, 'demo', named, commit, { failure: true }],
    ['dev', app, 'demo', named, published, { version: tag }],
    ['prod', app, 'demo', named, published, { version: tag, failure: true }],
    ['stage', app, 'demo', named, ['Deployment result']],
    ['dev', app, undefined, native, commit],
    ['dev', app, '', native, commit],
    ['dev', app, '@demo', native, commit],
    ['dev', app, 'demo\nextra', native, commit],
    ['dev', app, 'demo@example.invalid', native, commit],
    ['dev', app, '<!channel>', native, commit],
    ['dev', 'manual-user', 'demo', 'GitHub actor\nmanual-user', commit],
    ['dev', 'other[bot]', 'demo', 'GitHub actor\nother[bot]', commit],
    ['dev', app, 'demo', named, [], { preview: true }],
    ['dev', app, 'demo', named, commit.slice(0, 2), { cancelled: true }],
    ['dev', app, undefined, native, published, { version: tag, reusable: true }],
  ]) {
    const { version = '', reusable, failure, preview, cancelled } = options
    const github = { actor, ref: 'refs/heads/main', sha: 'a'.repeat(40) }
    const inputs = { stage, apply: !preview, ref: version || '#123', components: 'api', requested_by }
    if (reusable) inputs.release_sha = github.sha
    const outcome = failure ? 'failure' : 'success'
    const needs = {
      resolve: { result: 'success', outputs: { version } },
      plan: { result: version ? outcome : 'success' },
      deploy: { result: version ? 'skipped' : outcome },
    }
    const steps = { classify: { outputs: { version } } }
    const secrets = { SLACK_WEBHOOK_URL: webhook, SLACK_DEV_DEPLOYMENT_WEBHOOK_URL: webhook }
    const { render, enabled } = deploymentExpressions({ github, inputs, needs, steps, secrets }, cancelled)
    const title = reusable
      ? deploymentExpressions({ github, inputs: { command: 'publish', tag } }).render(release['run-name'])
      : render(deploy['run-name'])
    const sent = []
    for (const { command, env } of deploymentCommands({ render, enabled })) {
      const response = cli(command, {
        ...env, GITHUB_WORKFLOW: reusable ? release.name : deploy.name, GITHUB_ACTOR: actor, TEST_TITLE: title,
      })
      assert.equal(response.status, 0, response.stderr)
      assert.deepEqual(response.requests.map(r => r.method), ['GET', 'POST'])
      const message = response.requests[1].body
      const fields = message.blocks.flatMap(block => block.fields ?? [])
      assert.deepEqual(fields.filter(f => /^(Run|.* actor)\n/.test(f.text)), [
        { type: 'plain_text', text: 'Run\n' + title },
        { type: 'plain_text', text: expectedActor },
      ])
      assert.equal(message.text, command === 'approval' ? 'Deployment review requested' : stage + ' deployment: ' + outcome)
      sent.push(fields.find(f => f.text.startsWith('Phase\n')).text.slice('Phase\n'.length))
    }
    assert.deepEqual(sent, phases)
  }
})

test('Backoffice actor accepts a public username only on deployment notices', t => {
  const cli = cliHarness(t)
  const app = 'boxlite-backoffice-deployments[bot]'
  const login = 'test.1+user_-'.padEnd(39, 'a')
  const native = 'GitHub actor\n' + app
  for (const [command, name, actor] of [
    ['approval', login, 'Backoffice actor\n' + login],
    ['result', login + 'b', native],
    ['approval', '-demo', native],
    ['result', 'demo/extra', native],
    ['started', login, native],
  ]) {
    const result = cli(command, {
      GITHUB_ACTOR: app, DEPLOY_REQUESTED_BY: name, DEPLOY_ENVIRONMENT: 'dev',
      DEPLOY_REF: '#123', DEPLOY_RESULT: 'success', APPROVAL_PHASE: 'Commit preparation approval',
    })
    assert.equal(result.status, 0, result.stderr)
    const fields = result.requests.at(-1).body.blocks.flatMap(block => block.fields ?? [])
    assert.deepEqual(fields.filter(f => f.text.includes(' actor\n')), [{ type: 'plain_text', text: actor }])
  }
})

test('release notifications reject invalid identities and commands before contacting Slack', t => {
  const cli = cliHarness(t)
  for (const [command, environment, expected] of [
    ['tag-failed', { TAG: 'latest', MERGE_SHA: 'a'.repeat(40) }, 'Expected a verified tag and merge SHA'],
    ['tag-failed', { MERGE_SHA: 'bad' }, 'Expected a verified tag and merge SHA'],
    ['started', { TAG: 'v1.2.3-rc.1' }, 'Expected a verified release tag'],
    ['unknown-command', {}, 'Unknown release pipeline command'],
  ]) {
    const result = cli(command, environment)
    assert.equal(result.status, 1)
    assert.ok(result.stderr.includes(expected), result.stderr)
    assert.deepEqual(result.requests, [])
  }
})

test('release Slack links to the created draft or the run that verified or rejected the version', t => {
  const cli = cliHarness(t)
  const runUrl = 'https://github.com/' + repo + '/actions/runs/10'
  const draftUrl = 'https://github.com/' + repo + '/releases/tag/untagged-example'
  const mergeSha = 'b'.repeat(40)
  for (const [command, headline, button, url] of [
    ['draft-created', tag + ' tag pushed · draft release created', 'View draft release', draftUrl],
    ['started', tag + ' version verified · mbuild-release started', 'View run', runUrl],
    ['tag-failed', tag + ' tag creation failed', 'View run logs', runUrl],
    ['version-failed', 'Release PR version check failed', 'View run logs', runUrl],
    ['report', tag + ': Version check — failure', 'View run logs', runUrl],
  ]) {
    const result = cli(command, { DRAFT_URL: draftUrl, MERGE_SHA: mergeSha,
      RELEASE_RESULTS: JSON.stringify({ resolve: { result: 'failure', outputs: { version_failed: 'true' } } }),
    })
    assert.equal(result.status, 0, result.stderr)
    const [notification] = result.requests.filter(r => r.url === webhook)
    assert.equal(notification.body.text, headline)
    if (command === 'tag-failed') {
      assert.ok(notification.body.blocks.some(block => block.text?.text === 'Expected merge commit: ' + mergeSha))
    }
    const action = notification.body.blocks.at(-1).elements[0]
    assert.equal(action.text.text, button)
    assert.equal(action.url, url)
  }
  assert.equal(cli('started', { SLACK_WEBHOOK_URL: '' }).requests.length, 0)
  assert.notEqual(cli('started', { SLACK_TEST_STATUS: '500' }).status, 0)
  assert.notEqual(cli('draft-created', { DRAFT_URL: 'https://example.org' }).status, 0)
})

test('deployment CLI identifies the sender, approval batch and current run', (t) => {
  const cli = cliHarness(t)
  const env = {
    GITHUB_WORKFLOW: 'mdeploy-all',
    DEPLOY_ENVIRONMENT: 'dev',
    APPROVAL_PHASE: 'Commit preparation approval',
  }
  const result = cli('approval', env)
  assert.equal(result.status, 0, result.stderr)
  const message = result.requests.find((r) => r.url === webhook).body
  assert.equal(message.blocks.at(-1).elements[0].url, 'https://github.com/' + repo + '/actions/runs/10')
  const fields = message.blocks.flatMap((b) => b.fields ?? [])
  for (const value of [env.GITHUB_WORKFLOW, env.DEPLOY_ENVIRONMENT, env.APPROVAL_PHASE, 'github-actor', displayTitle]) {
    assert.ok(fields.some((f) => f.type === 'plain_text' && f.text.endsWith('\n' + value)))
  }
  const disabled = cli('approval', { ...env, SLACK_WEBHOOK_URL: '' })
  assert.equal(disabled.status, 0, disabled.stderr)
  assert.deepEqual(disabled.requests, [])
})

test('required assets agree with the real Release snapshot and production consumers', () => {
  const required = releaseAssets(tag)
  assert.ok(
    required.every((name) => snapshot.assets.some((asset) => asset.name === name)),
    snapshot.source,
  )
  const runner = runnerArtifactFor({ selector: { kind: 'release', version: tag.slice(1) } })
  assert.ok(required.includes(runner.tarballName))
  assert.ok(required.includes(runner.tarballName + '.sha256'))
  const installer = readFileSync(new URL('scripts/ci/install-e2e-release.sh', root), 'utf8')
  const python = e2eWorkflow.jobs.e2e.steps.find((step) => step.name === 'Setup Python for release wheel').with[
    'python-version'
  ]
  const variables = { tag, version: tag.slice(1), abi: 'cp' + python.replace('.', '') }
  const downloads = [...installer.matchAll(/^\s*(?:wheel|package|platform|archive)="([^"]+)"/gm)].map((match) =>
    match[1].replace(/\$\{(\w+)\}|\$(tag)\b/g, (_, name, bare) => variables[name ?? bare]),
  )
  assert.equal(downloads.length, 5)
  for (const name of downloads) assert.ok(required.includes(name), name)
})

test('availability is based on uploaded, nonempty assets from the requested tag', async () => {
  const pending = structuredClone(snapshot.assets)
  pending.find((asset) => asset.name === 'install.sh').state = 'starter'
  const h = harness({ assets: (read) => (read === 1 ? pending : snapshot.assets) })
  await h.client.waitForAssets()
  assert.equal(h.waits.length, 1)
  assert.match(h.logs[0], /install.sh/)
  assert.ok(h.calls[0].path.endsWith('/releases/tags/' + tag))
  assert.ok(h.calls.every((call) => call.method === 'GET'))
})

test('missing and empty assets time out with the missing filename', async () => {
  for (const missing of ['install.sh', 'boxlite-runner-' + tag + '-linux-amd64.tar.gz.sha256']) {
    const h = harness({
      advance: 3 * 60 * 60 * 1000,
      assets: () => snapshot.assets.map((asset) => (asset.name === missing ? { ...asset, size: 0 } : asset)),
    })
    await assert.rejects(
      h.client.waitForAssets(),
      (error) => error.message.includes('Timed out') && error.message.includes(missing),
    )
    assert.equal(h.waits.length, 1)
  }
})

test('asset pagination reads beyond the first page', async () => {
  const h = harness({
    assets: (_, path) =>
      path.endsWith('page=1')
        ? Array.from({ length: 100 }, (_, index) => ({ name: 'other-' + index, size: 1, state: 'uploaded' }))
        : snapshot.assets,
  })
  await h.client.waitForAssets()
  assert.ok(h.calls.some((call) => call.path.endsWith('page=2')))
})

test('asset authentication and malformed responses are failures, not absence', async () => {
  for (const response of [json({}, 403), json({ unexpected: true })]) {
    const h = harness({ respond: (call) => (call.path.includes('/assets?') ? response.clone() : undefined) })
    await assert.rejects(h.client.waitForAssets(), /HTTP 403|Malformed/)
    assert.equal(h.waits.length, 0)
  }
})

test('null release responses are classified as malformed API data', async () => {
  const h = harness({ respond: (call) => (call.path.includes('/releases/tags/') ? json(null) : undefined) })
  await assert.rejects(h.client.waitForAssets(), /Malformed GitHub JSON/)
})

test('the failure notification identifies the failed packaging job', () => {
  for (const name of ['package-runtime', 'package-node']) {
    const results = { resolve: { result: 'success' }, [name]: { result: 'failure' }, distribution: { result: 'skipped' } }
    const { phase, payload } = releaseReport({ repo, tag, runId: '10', results })
    assert.equal(phase, name)
    assert.match(payload.text, /failure/)
  }
})

test('release Slack identifies the stopped restore job and keeps skipped builds in the details', t => {
  const cli = cliHarness(t)
  const { jobs } = load(readFileSync(new URL('.github/workflows/mbuild-release.yml', root), 'utf8'))
  for (const [lane, build, state] of [
    ['reuse', 'build-runtime', 'failure'], ['reuse-other', 'build-runtime-other', 'failure'],
    ['reuse', 'build-runtime', 'cancelled'], ['reuse-other', 'build-runtime-other', 'cancelled'],
  ]) {
    const results = Object.fromEntries(jobs.report.needs.map(job => [job, { result: 'skipped' }]))
    results.resolve.result = 'success'
    results[lane].result = state
    assert.ok(jobs[build].needs.includes(lane))
    const report = cli('report', { RELEASE_RESULTS: JSON.stringify(results) })
    assert.equal(report.status, 0, report.stderr)
    const message = report.requests.find(request => request.url === webhook).body
    const label = jobs[lane].name
    assert.equal(message.text, tag + ': ' + label + ' — ' + state)
    assert.equal(message.blocks[0].text.text, message.text)
    assert.ok(message.blocks.flatMap(block => block.fields ?? []).some(field => field.text === 'Phase\n' + label))
    assert.ok(report.summary.includes('| ' + build + ' | skipped |'))
    assert.ok(report.summary.includes('| ' + label + ' | ' + state + ' |'))
  }
})

test('release failure headlines prefer a failure to cancellation and never blame a skipped job', () => {
  const report = results => releaseReport({ repo, tag, runId: '10', results })
  const failed = report({ 'build-node': { result: 'cancelled' }, 'draft-node': { result: 'failure' } })
  assert.equal(failed.payload.text, tag + ': draft-node — failure')
  const skipped = report({ resolve: { result: 'success' }, 'build-node': { result: 'skipped' } })
  assert.equal(skipped.payload.text, tag + ': Release — stopped')
})

test('Slack payloads are JSON, while HTTP and transport failures do not expose webhook secrets', async () => {
  const payload = releaseReport({ repo, tag, runId: '10', results: {} }).payload
  await sendSlack(webhook, payload, async (url, init) => {
    assert.equal(url, webhook)
    assert.deepEqual(JSON.parse(init.body), payload)
    assert.equal(init.redirect, 'error')
    return new Response('ok')
  })
  for (const request of [
    async () => new Response('private provider body', { status: 500 }),
    async () => {
      throw new Error('transport failed at ' + webhook)
    },
  ]) {
    await assert.rejects(sendSlack(webhook, payload, request), (error) => {
      assert.match(error.message, /Slack notification failed/)
      assert.doesNotMatch(error.message, /private-fixture-token|private provider body/)
      return true
    })
  }
  for (const value of [
    '',
    'http://hooks.slack.com/services/T/B/token',
    'https://example.com/services/T/B/token',
    'https://hooks.slack.com.evil.example/services/T/B/token',
    'https://evil.example/hooks.slack.com/services/T/B/token',
    'https://hooks.slack.com@evil.example/services/T/B/token',
    'https://user:password@hooks.slack.com/services/T/B/token',
    webhook + '?token=private',
  ]) {
    assert.throws(() => slackWebhook(value), /SLACK_WEBHOOK_URL/)
  }
})

test('prod review combines dev E2E success with the approval button; failed acceptance has its own report', (t) => {
  const cli = cliHarness(t)
  const approval = cli('approval', {
    DEPLOY_ENVIRONMENT: 'prod',
    APPROVAL_PHASE: 'Release deployment approval',
    ACCEPTED_TAG: tag,
  })
  const messages = approval.requests.filter((req) => req.url === webhook)
  assert.equal(messages.length, 1)
  assert.match(messages[0].body.text, /dev E2E passed/i)
  assert.ok(messages[0].body.text.includes(tag))
  const button = messages[0].body.blocks.at(-1).elements[0]
  assert.equal(button.text.text, 'Review prod deployment')
  assert.equal(button.url, 'https://github.com/' + repo + '/actions/runs/10')
  for (const outcome of ['failure', 'cancelled', 'skipped']) {
    const results = {
      resolve: { result: 'success' },
      publish: { result: 'success' },
      dev: { result: 'failure', outputs: { e2e_result: outcome } },
    }
    const response = cli('report', { RELEASE_RESULTS: JSON.stringify(results) })
    assert.equal(response.status, 0, response.stderr)
    assert.ok(response.summary.includes('| E2E cloud | ' + outcome + ' |'))
    const message = response.requests.find((req) => req.url === webhook).body
    assert.equal(message.blocks.at(-1).elements[0].url, 'https://github.com/' + repo + '/actions/runs/10')
    assert.equal(message.blocks.at(-1).elements[0].text.text, 'View run logs')
    assert.ok(message.blocks.some((block) => block.fields?.some((field) => field.text === 'E2E cloud\n' + outcome)))
  }
  const preflight = cli('report', {
    RELEASE_RESULTS: JSON.stringify({
      resolve: { result: 'success' },
      publish: { result: 'success' },
      distribution: { result: 'skipped' },
      dev: { result: 'failure' },
    }),
  })
  assert.match(preflight.summary, /Dev deployment and acceptance \| failure/)
  const preflightButton = preflight.requests.find((r) => r.url === webhook).body.blocks.at(-1).elements[0]
  assert.equal(preflightButton.text.text, 'View run logs')
  assert.equal(preflightButton.url, 'https://github.com/' + repo + '/actions/runs/10')
  const missing = cli('report', { SLACK_WEBHOOK_URL: '' })
  assert.equal(missing.status, 0)
  assert.deepEqual(missing.requests, [])
  const failed = cli('report', { SLACK_TEST_STATUS: '503' })
  assert.equal(failed.status, 1)
  assert.match(failed.summary, /Release assets/)
})

test('deployment success and failure notifications link to the run and render the ref as plain text', (t) => {
  const cli = cliHarness(t)
  for (const result of ['success', 'failure']) {
    const response = cli('result', { DEPLOY_ENVIRONMENT: 'stage', DEPLOY_REF: '#123', DEPLOY_RESULT: result })
    assert.equal(response.status, 0, response.stderr)
    const message = response.requests.find((req) => req.url === webhook).body
    assert.equal(
      message.blocks.at(-1).elements[0].text.text,
      result === 'failure' ? 'View run logs' : 'View deployment run',
    )
    assert.equal(message.text, 'stage deployment: ' + result)
    assert.deepEqual(message.blocks.at(-2).text, { type: 'plain_text', text: 'Ref: #123' })
    assert.equal(message.blocks.at(-1).elements[0].url, 'https://github.com/' + repo + '/actions/runs/10')
  }
})

test('asset preflight rejects an invalid webhook before reading GitHub and works without Slack', (t) => {
  const cli = cliHarness(t)
  const invalid = cli('assets', { SLACK_WEBHOOK_URL: 'malformed' })
  assert.equal(invalid.status, 1)
  assert.deepEqual(invalid.requests, [])
  const assets = cli('assets', { SLACK_WEBHOOK_URL: '' })
  assert.equal(assets.status, 0, assets.stderr)
  assert.equal(assets.requests.length, 2)
})

test('release webhook links the failed attempt and its approval with a candidate-specific instruction', t => {
  const cli = cliHarness(t)
  const request = cli('override-request', { EVIDENCE_ID: '809', DEPLOYMENT_ATTEMPT: '1', E2E_ATTEMPT: '2', FAILURE_JOB_ID: '91' })
  assert.equal(request.status, 0, request.stderr)
  const notice = request.requests.find(r => r.url === webhook).body
  assert.match(JSON.stringify(notice), /attempt 2/)
  assert.match(JSON.stringify(notice), /artifacts\/809/)
  assert.deepEqual(notice.blocks.at(-1).elements.map(b => b.text.text), ['View failed E2E logs', 'Review E2E waiver'])
  const run = 'https://github.com/' + repo + '/actions/runs/10'
  assert.deepEqual(notice.blocks.at(-1).elements.map(b => b.url), [run + '/job/91', run])
  assert.match(request.summary, /Review deployments → release-e2e-override, enter your reason/)
  assert.match(request.summary, /package publication/)
  const api = cli('override-request', { EVIDENCE_ID: '810', E2E_ATTEMPT: '2', FAILURE_JOB_ID: '92', RUNNER_VERSION: 'v0.17.3' })
  assert.equal(api.status, 0, api.stderr)
  assert.match(api.summary, /Runner v0\.17\.3/)
  assert.doesNotMatch(api.summary, /package publication/)
  const waived = cli('report', { RELEASE_RESULTS: JSON.stringify({
    dev: { result: 'success', outputs: { e2e_result: 'failure' } }, 'e2e-override': { result: 'success' },
  }) })
  assert.match(waived.summary, /dev E2E 失败，已人工豁免/)
  const rejected = cli('report', { RELEASE_RESULTS: JSON.stringify({
    dev: { result: 'success', outputs: { e2e_result: 'failure' } }, 'e2e-override': { result: 'failure' },
  }) })
  assert.match(rejected.summary, /E2E waiver \| failure/)
  assert.equal(rejected.requests.find(r => r.url === webhook).body.blocks.at(-1).elements[0].url, run)
})

test('prod review of a waived candidate never announces a passing test suite', t => {
  const result = cliHarness(t)('approval', { DEPLOY_ENVIRONMENT: 'prod', ACCEPTED_TAG: tag, E2E_WAIVED: 'true' })
  const message = result.requests.find(req => req.url === webhook).body
  assert.match(message.text, /failed.*waived.*prod/i)
})
