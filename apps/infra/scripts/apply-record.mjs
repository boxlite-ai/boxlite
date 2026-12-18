// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { appendFileSync, readFileSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { isDeepStrictEqual } from 'node:util'

const sha = /^[a-f0-9]{40}$/
const digestPin = /^sha256:[a-f0-9]{64}$/
const versionId = /^[!-~]{1,1024}$/

function dispatch(env) {
  return {
    run: env.GITHUB_RUN_ID, workflow: env.GITHUB_SHA,
    stage: env.STAGE, selector: env.SELECTOR, components: env.COMPONENTS,
  }
}

function validBuilds(builds, request, source) {
  if (!builds || builds.components !== request.components || !builds.bucket ||
      !['api', 'runner', 'api+runner'].includes(request.components)) return false
  const release = request.selector.startsWith('v')
  if (builds.tag !== (release ? request.selector + '-' + source : source)) return false
  if (request.components !== 'api+runner' && !digestPin.test(builds.peer)) return false
  const { runner, images } = builds
  if (request.components !== 'runner' && (typeof images?.api !== 'string' ||
      !digestPin.test(images.api.split('@').at(-1)))) return false
  if (request.components === 'api') return runner === null
  return runner?.sha === source && digestPin.test(runner.archive) &&
    (release ? digestPin.test(runner.manifest) : runner.manifest === undefined)
}

// Resolve retries before consulting a moving PR merge ref. Restrict the record
// to the exact JSON written here so duplicated names cannot shadow an input.
export function originalInputs(text, env) {
  const entry = JSON.parse(text)
  const { source, infrastructure, request, version, digest, stack, builds } = entry
  const expectedInfra = request?.selector?.startsWith('v') ? env.GITHUB_SHA : source
  if (text !== JSON.stringify(entry) || !isDeepStrictEqual(request, dispatch(env)) ||
      entry.attempt !== '1' || !/^[1-9]\d*$/.test(request.run) || !sha.test(request.workflow) ||
      typeof source !== 'string' || !sha.test(source) || typeof request.selector !== 'string' || infrastructure !== expectedInfra ||
      (sha.test(request.selector) && request.selector !== source) ||
      typeof version !== 'string' || !versionId.test(version) || !/^[a-f0-9]{64}$/.test(digest) ||
      !stack?.app || stack.stage !== request.stage || !stack.region ||
      (stack.home === 'gcp' ? typeof entry.protocol !== 'string' || !/^[01]{2}$/.test(entry.protocol) ||
        (env.PROXY_PROTOCOL !== undefined && env.PROXY_PROTOCOL !== entry.protocol) ||
        builds?.region !== stack.region || !validBuilds(builds, request, source) : builds !== undefined)) {
    throw new Error('Invalid or changed deployment inputs. Start a new deployment.')
  }
  return entry
}

export function stackOf({ app, stage, home, project, region }) {
  return { app, stage, home, project, region }
}

export function verifiedDigest(config, values, { valuesOfGroup, compareDigest }) {
  const digest = config.envDigest
  if (!digest) throw new Error('No digest group declared for this deployment')
  const group = valuesOfGroup({ group: digest.group, groups: config.envSelectGroup,
    values, where: config.basePath, optional: [...(config.envOptional?.[digest.group] ?? []), digest.key] })
  if (!compareDigest({ values: group, digestKey: digest.key }).matches)
    throw new Error('Stage configuration digest mismatch')
  return group[digest.key]
}

export async function captureInputs(env, tools) {
  const { config, scope, backend, currentVersion, readEnvironment, selectBuilds } = tools
  const { home, app, stage, region, project } = scope
  const clients = { clients: backend, app, stage }
  const version = await currentVersion(clients)
  if (env.MSTAGE_VERSION && version !== env.MSTAGE_VERSION) throw new Error('Stage version changed before capture')
  if (!app || stage !== env.STAGE || !version || !versionId.test(version) || !config.envDigest)
    throw new Error('Cannot select a versioned mstage snapshot')
  const values = await readEnvironment({ ...clients, versionId: version })
  const digest = verifiedDigest(config, values, tools)
  const builds = home === 'gcp' ? (await selectBuilds({
    app, stage, region, components: env.COMPONENTS, tag: env.BOXLITE_IMAGE_TAG,
    configRoot: config.root, environment: { ...env, RUNNERS: values.RUNNERS, DEFAULT_RUNNER_NAME: values.DEFAULT_RUNNER_NAME },
    existing: env.COMPONENTS === 'api+runner' ? undefined : await tools.readExisting(values),
    project,
  })).builds : undefined
  const record = {
    protocol: home === 'gcp' ? env.PROXY_PROTOCOL : undefined,
    request: dispatch(env), attempt: env.GITHUB_RUN_ATTEMPT, source: env.SOURCE_SHA,
    infrastructure: env.INFRA_SHA, stack: stackOf(scope), version, digest, builds,
  }
  return JSON.stringify(originalInputs(JSON.stringify(record), env))
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const env = process.env
  const file = resolve(env.RUNNER_TEMP, 'apply-record.json')
  if (process.argv[2] === 'resolve') {
    const { source } = originalInputs(readFileSync(file, 'utf8'), env)
    appendFileSync(env.GITHUB_OUTPUT, 'sha=' + source + '\n')
  } else if (process.argv[2] === 'capture') {
    const load = path => import(pathToFileURL(resolve(path)).href)
    const [{ loadConfig }, { resolveScope }, { resolveDeployTarget }, store, { selectBuilds }, { valuesOfGroup }, { compareDigest }] =
      await Promise.all(['mstage/src/config/load.ts', 'mstage/src/aws/precedence.ts', 'mdeploy/src/deploy.ts',
        'mstage/src/environment/store.ts', 'mdeploy/src/apply-builds.ts',
        'mstage/src/environment/select-group.ts', 'mstage/src/environment/digest.ts'].map(load))
    const config = loadConfig()
    const scope = resolveScope({ options: { stage: env.STAGE }, config })
    const { backend, readExisting } = await resolveDeployTarget({ config, scope })
    const text = await captureInputs(env, { config, scope, backend, readExisting, ...store, selectBuilds, valuesOfGroup, compareDigest })
    writeFileSync(file, text, { flag: 'wx', mode: 0o600 })
  } else throw new Error('Expected capture or resolve')
}
