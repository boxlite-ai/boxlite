import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { runInNewContext } from 'node:vm'
import { load } from 'js-yaml'

const fromRoot = path => load(readFileSync(new URL('../../../' + path, import.meta.url), 'utf8'))
const workflow = fromRoot('.github/workflows/start-product-release.yml')
const { classify, start } = workflow.jobs
const step = start.steps.find(s => s.run?.includes('contents/Cargo.toml'))
const tagStep = start.steps.find(s => s.id === 'tag')
const draftStep = start.steps.find(s => s.id === 'draft')
const dispatchStep = start.steps.find(s => s.run?.includes('gh workflow run'))

test('only a release PR merged into main can enter the write job', async () => {
  assert.deepEqual(workflow.on, { pull_request_target: { branches: ['main'], types: ['closed'] } })
  assert.equal(classify.if, 'github.event.pull_request.merged')
  assert.deepEqual(workflow.permissions, { contents: 'read' })
  assert.equal(classify.permissions, undefined)
  const [checkout, classifier] = classify.steps
  assert.equal(checkout.with.ref, undefined, 'use the base-context revision')
  assert.equal(checkout.with['persist-credentials'], false)
  assert.equal(classifier.uses, './.github/actions/is-release-pr')
  assert.equal(start.needs, 'classify')
  assert.equal(start.if, "needs.classify.outputs.is-release == 'true'")
  assert.deepEqual(start.permissions, { contents: 'write', actions: 'write' })
  assert.deepEqual(classify.outputs, {
    'is-release': `\${{ steps.${classifier.id}.outputs.is-release }}`,
    version: `\${{ steps.${classifier.id}.outputs.version }}`,
  })
  assert.equal(step.env.VERSION, '${{ needs.classify.outputs.version }}')
  assert.equal(step.env.MERGE_SHA, '${{ github.event.pull_request.merge_commit_sha }}')
  const [senderCheckout, prepare, tag, draft, notice, publish] = start.steps
  assert.equal(senderCheckout.uses, 'actions/checkout@v5')
  assert.equal(senderCheckout.with.ref, '${{ github.workflow_sha }}')
  assert.equal(senderCheckout.with['persist-credentials'], false)
  assert.deepEqual(senderCheckout.with['sparse-checkout'].trim().split('\n'), [
    '/apps/infra/scripts/check-release-version.py', '/apps/infra/scripts/release-pipeline.mjs',
  ])
  assert.equal(prepare, step)
  assert.equal(notice.env.SLACK_WEBHOOK_URL, '${{ secrets.SLACK_WEBHOOK_URL }}')
  assert.equal(notice.env.DRAFT_URL, '${{ steps.draft.outputs.draft_url }}')
  assert.equal(notice.env.TAG, '${{ steps.version.outputs.tag }}')
  assert.equal(prepare.id, 'version')
  assert.equal(tag, tagStep)
  assert.equal(draft, draftStep)
  assert.deepEqual(tag.env, draft.env)
  assert.equal(notice.env.MERGE_SHA, step.env.MERGE_SHA)
  assert.equal(draft.env.TAG, notice.env.TAG)
  assert.equal(draft.env.MERGE_SHA, step.env.MERGE_SHA)
  assert.equal(notice['continue-on-error'], true)
  assert.match(notice.with.script, /release-pipeline\.mjs', process.env.NOTICE/)
  assert.equal(publish, dispatchStep)
  assert.equal(publish.env.TAG, notice.env.TAG)

  const action = fromRoot(classifier.uses + '/action.yml')
  const impl = action.runs.steps[0]
  assert.equal(action.outputs.version.value, `\${{ steps.${impl.id}.outputs.version }}`)
  for (const [title, expected, version] of [
    ['CHORE(RELEASE): bump version to 1.2.3', true, '1.2.3'],
    ['chore(release): bump version to 1.2.3 extra', true, '1.2.3 extra'],
    ['fix: unrelated merge', false, undefined],
  ]) {
    const outputs = {}
    const payload = { pull_request: { title, head: { repo: { fork: true } } } }
    const result = await runInNewContext(`(async () => { ${impl.with.script} })()`, {
      context: { eventName: 'pull_request_target', payload },
      core: { setOutput: (key, value) => { outputs[key] = value } },
    })
    assert.equal(result, expected)
    assert.equal(outputs.version, version)
  }
})

test('Slack distinguishes failed tag writes from failed version checks and draft writes', () => {
  const notice = start.steps.find(step => step.env?.NOTICE)
  const expression = value => value.replace(/^\$\{\{\s*|\s*\}\}$/g, '')
  const shouldNotify = new Function('steps', 'cancelled', 'return ' + expression(notice.if))
  const command = new Function('steps', 'return ' + expression(notice.env.NOTICE))
  for (const [version, tagOutcome, draftOutcome, expected] of [
    ['success', 'success', 'success', 'draft-created'], ['failure', 'skipped', 'skipped', 'version-failed'],
    ['success', 'failure', 'skipped', 'tag-failed'], ['success', 'success', 'failure', undefined],
    ['skipped', 'skipped', 'skipped', undefined],
  ]) {
    const steps = { version: { outcome: version }, tag: { outcome: tagOutcome }, draft: { outcome: draftOutcome } }
    assert.equal(shouldNotify(steps, () => false) ? command(steps) : undefined, expected)
    assert.equal(shouldNotify(steps, () => true), false)
  }
})

test('the merged manifest authorizes one tag and draft before dispatch', t => {
  const dir = mkdtempSync(join(tmpdir(), 'start-release-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const sha = 'a'.repeat(40)
  const repo = 'example/boxlite'
  const version = '1.2.3'
  const tag = 'v' + version
  const log = join(dir, 'calls')
  const ref = join(dir, 'tag')
  const output = join(dir, 'output')
  const draftUrl = 'https://github.com/' + repo + '/releases/tag/untagged-fixture'
  // The fake API refuses duplicate ref creation and records the exact wire arguments.
  writeFileSync(join(dir, 'gh'), `#!/bin/sh
set -eu
echo "$*" >> calls
case "$1 $2" in
  'api -H') test -f manifest && cat manifest ;;
  'api --method')
    case "$4" in
      */git/refs) test "$FAIL_TAG" = no && mkdir tag ;;
      */releases) test "$FAIL_DRAFT" = no && echo "$DRAFT_URL" ;;
      *) exit 3 ;;
    esac ;;
  'workflow run') test "$FAIL_DISPATCH" = no ;;
  *) exit 3 ;;
esac
`, { mode: 0o755 })
  const run = (overrides = {}) => {
    writeFileSync(log, '')
    writeFileSync(output, '')
    const env = {
      PATH: dir + ':' + process.env.PATH, SHLVL: '1', GITHUB_REPOSITORY: repo, MERGE_SHA: sha, VERSION: version,
      GITHUB_WORKSPACE: fileURLToPath(new URL('../../../', import.meta.url)), GITHUB_OUTPUT: output,
      DRAFT_URL: draftUrl, FAIL_TAG: 'no', FAIL_DRAFT: 'no', FAIL_DISPATCH: 'no', ...overrides,
    }
    const shell = script => spawnSync('bash', ['-c', script], { cwd: dir, encoding: 'utf8', env })
    let result = shell(step.run)
    if (result.status === 0) {
      env.TAG = readFileSync(output, 'utf8').trim().replace(/^tag=/, '')
      writeFileSync(output, '')
      result = shell(tagStep.run)
      if (result.status === 0) result = shell(draftStep.run)
    }
    if (result.status === 0) {
      assert.equal(readFileSync(output, 'utf8').trim(), 'draft_url=' + draftUrl)
      result = shell(dispatchStep.run)
    }
    return { ...result, calls: readFileSync(log, 'utf8').trim().split('\n').filter(Boolean) }
  }
  const read = `api -H Accept: application/vnd.github.raw+json repos/${repo}/contents/Cargo.toml?ref=${sha}`
  const create = `api --method POST repos/${repo}/git/refs --silent -f ref=refs/tags/${tag} -f sha=${sha}`
  const draft = `api --method POST repos/${repo}/releases -f tag_name=${tag} -f target_commitish=${sha} -F draft=true -F generate_release_notes=true --jq .html_url`
  const dispatch = `workflow run mbuild-release.yml --repo ${repo} --ref main -f command=publish -f tag=${tag}`
  for (const overrides of [{ VERSION: '01.2.3' }, { VERSION: '1.2.3-rc.1' }, { VERSION: '1.2.3 extra' }, { MERGE_SHA: 'main' }]) {
    const result = run(overrides)
    assert.notEqual(result.status, 0)
    assert.deepEqual(result.calls, [])
  }
  for (const manifest of [
    undefined,
    '[workspace.package]\nversion = "2.0.0"',
    '[workspace.package]\nversion = "1.2.3\\n"',
  ]) {
    if (manifest) writeFileSync(join(dir, 'manifest'), manifest)
    const result = run()
    assert.notEqual(result.status, 0)
    assert.deepEqual(result.calls, [read])
  }
  writeFileSync(join(dir, 'manifest'), '[other]\nversion = "9.9.9"\n[workspace.package]\nversion = "1.2.3"')
  const denied = run({ FAIL_TAG: 'yes' })
  assert.notEqual(denied.status, 0)
  assert.deepEqual(denied.calls, [read, create])
  assert.equal(existsSync(ref), false)

  const published = run()
  assert.equal(published.status, 0, published.stderr)
  assert.deepEqual(published.calls, [read, create, draft, dispatch])
  const duplicate = run()
  assert.notEqual(duplicate.status, 0)
  assert.deepEqual(duplicate.calls, [read, create])

  rmSync(ref, { recursive: true })
  const failedDraft = run({ FAIL_DRAFT: 'yes' })
  assert.notEqual(failedDraft.status, 0)
  assert.deepEqual(failedDraft.calls, [read, create, draft])
  assert.equal(readFileSync(output, 'utf8'), '')
  assert.ok(existsSync(ref))

  rmSync(ref, { recursive: true })
  const interrupted = run({ FAIL_DISPATCH: 'yes' })
  assert.notEqual(interrupted.status, 0)
  assert.deepEqual(interrupted.calls, [read, create, draft, dispatch])
  assert.ok(existsSync(ref))
  assert.match(interrupted.stdout, /Check the mbuild-release run history/)
})
