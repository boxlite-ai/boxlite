import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import { load } from 'js-yaml'

const fromRoot = path => load(readFileSync(new URL('../../../' + path, import.meta.url), 'utf8'))
const workflow = fromRoot('.github/workflows/start-product-release.yml')
const { classify, start } = workflow.jobs
const step = start.steps[0]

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
  assert.equal(start.steps.length, 1, 'the write job executes no checkout')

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

test('the merged manifest authorizes exactly one tag creation and release dispatch', t => {
  const dir = mkdtempSync(join(tmpdir(), 'start-release-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const sha = 'a'.repeat(40)
  const repo = 'example/boxlite'
  const version = '1.2.3'
  const tag = 'v' + version
  const log = join(dir, 'calls')
  const ref = join(dir, 'tag')
  // The fake API refuses duplicate ref creation and records the exact wire arguments.
  writeFileSync(join(dir, 'gh'), `#!/bin/sh
set -eu
echo "$*" >> calls
case "$1 $2" in
  'api -H') test -f manifest && cat manifest ;;
  'api --method') mkdir tag ;;
  'workflow run') test "$FAIL_DISPATCH" = no ;;
  *) exit 3 ;;
esac
`, { mode: 0o755 })
  const run = (overrides = {}) => {
    writeFileSync(log, '')
    const result = spawnSync('bash', ['-c', step.run], {
      cwd: dir, encoding: 'utf8',
      env: { PATH: dir + ':' + process.env.PATH, GITHUB_REPOSITORY: repo, MERGE_SHA: sha, VERSION: version, FAIL_DISPATCH: 'no', ...overrides },
    })
    return { ...result, calls: readFileSync(log, 'utf8').trim().split('\n').filter(Boolean) }
  }
  const read = `api -H Accept: application/vnd.github.raw+json repos/${repo}/contents/Cargo.toml?ref=${sha}`
  const create = `api --method POST repos/${repo}/git/refs --silent -f ref=refs/tags/${tag} -f sha=${sha}`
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
  const published = run()
  assert.equal(published.status, 0, published.stderr)
  assert.deepEqual(published.calls, [read, create, dispatch])
  const duplicate = run()
  assert.notEqual(duplicate.status, 0)
  assert.deepEqual(duplicate.calls, [read, create])

  rmSync(ref, { recursive: true })
  const interrupted = run({ FAIL_DISPATCH: 'yes' })
  assert.notEqual(interrupted.status, 0)
  assert.deepEqual(interrupted.calls, [read, create, dispatch])
  assert.ok(existsSync(ref))
  assert.match(interrupted.stdout, /Check the mbuild-release run history/)
})
