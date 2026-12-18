import { isDeepStrictEqual } from 'node:util'
import type { MstageConfig } from 'mstage/config'
import { resolveScope, type Scope } from 'mstage/scope'
import { resolveHome } from 'mstage/home'
import { releaseImageDigests } from 'mbuild/address'
import { componentTargets, type Components, type DeployedResource } from './components.ts'
import { spawnWith, type RunCommand } from './upgrade-runners.ts'
import { pinApiImage } from '../stack/image.ts'
import { gcpRunnerArtifactsBucket, pinRunnerArchive, resolveRunnerBinary } from '../stack/runner-binary.ts'

async function currentStageVersion(scope: Scope) {
  if (!scope.app || !scope.stage) throw new Error('Cannot verify an unnamed stage')
  const { backend } = await resolveHome({ scope })
  return backend.currentVersion({ app: scope.app, stage: scope.stage })
}

export async function verifyApplyVersion(
  config: MstageConfig,
  stage: string,
  environment: NodeJS.ProcessEnv,
  current = currentStageVersion,
) {
  if (!environment.BOXLITE_APPLY_BUILDS) return
  const version = environment.BOXLITE_APPLY_VERSION
  const scope = resolveScope({ options: { stage }, config, environment })
  if (!version || !scope.app || scope.stage !== stage || (await current(scope)) !== version)
    throw new Error('Stage configuration changed while acquiring the deployment lock')
}

type Selection = {
  app: string
  stage: string
  region: string
  components: Components
  tag: string
  configRoot: string
  environment: NodeJS.ProcessEnv
  existing?: DeployedResource[]
  run?: RunCommand
  project: string
}

// Read only immutable image and archive identities. Never copy a service
// template or an installation script into the workflow artifact.
function unchangedDigest({ app, stage, environment, components, existing }: Selection) {
  if (components === 'api+runner') return undefined
  if (!existing) throw new Error('Missing peer stack state')
  const targets = componentTargets({
    app,
    stage,
    environment,
    components: components === 'api' ? 'runner' : 'api',
    resources: existing,
  })
  const digests = new Set<string>()
  for (const urn of targets.filter((name) => !name.endsWith('*'))) {
    const matching = existing.filter((resource) => resource.urn === urn)
    const inputs = matching[0]?.inputs
    if (matching.length !== 1 || !inputs) throw new Error('Ambiguous peer resource')
    if (components === 'runner') {
      const containers = inputs.template?.containers
      const digest = containers?.[0]?.image?.match(/@(sha256:[a-f0-9]{64})$/)?.[1]
      if (containers?.length !== 1 || !digest) throw new Error('Missing pinned API or worker image')
      digests.add(digest)
    } else {
      const swaps = inputs.osPolicies
        ?.flatMap((policy) => policy.resourceGroups ?? [])
        .flatMap((group) => group.resources ?? [])
        .filter((resource) => resource.id === 'swap-binary')
      const script = swaps?.[0]?.exec?.enforce?.script
      if (swaps?.length !== 1 || !script) throw new Error('Missing Runner installation policy')
      const pins = [...script.matchAll(/^(?:RUNNER_ARCHIVE='sha256:|\[ "\$ACTUAL" = ')([a-f0-9]{64})'/gm)]
      if (!pins.length) throw new Error('Missing pinned Runner archive')
      for (const pin of pins) digests.add('sha256:' + pin[1])
    }
  }
  const [digest] = digests
  if (digests.size !== 1 || !digest) throw new Error('Peer artifacts differ. Use a combined Apply.')
  return digest
}

// CI resolves these once for the run. The stack repeats the lookup under its
// lock and consumes the same values it compared, including on a partial Apply.
export async function selectBuilds(selection: Selection) {
  const {
    app,
    stage,
    region,
    project,
    components,
    tag,
    configRoot,
    environment,
    run = spawnWith({ ...process.env, ...selection.environment }),
  } = selection
  const peer = unchangedDigest(selection)
  const staging = { cloud: 'gcp' as const, bucket: gcpRunnerArtifactsBucket({ app, stage, project }) }
  const selected = resolveRunnerBinary({ environment, configRoot, staging })
  const release = environment.BOXLITE_RELEASE_DIGESTS
  const api = components !== 'runner'
  const runner = components !== 'api'
  const pinnedApiImage = api && !release ? await pinApiImage({ stage, region, project, tag, run }) : undefined
  const runnerBinary = runner ? pinRunnerArchive(selected, run) : selected
  const images = release ? releaseImageDigests(release, tag, api ? ['api'] : []) : undefined
  const archive = runnerBinary.release?.pins
  if (
    runner &&
    (release
      ? !archive || !tag.endsWith('-' + archive.sha)
      : selected.source === 'build' && (environment.RUNNER_ARTIFACT_REF !== tag || !runnerBinary.archiveSha))
  ) {
    throw new Error('Runner does not match the selected deployment source')
  }
  const builds = {
    bucket: staging.bucket,
    region,
    tag,
    components,
    ...(peer && { peer }),
    images: images ?? (api ? { api: pinnedApiImage } : {}),
    runner: runner ? (archive ?? { sha: tag, archive: 'sha256:' + runnerBinary.archiveSha }) : null,
  }
  const recorded = environment.BOXLITE_APPLY_BUILDS
  if (recorded !== undefined && !isDeepStrictEqual(JSON.parse(recorded), builds)) {
    throw new Error('Deployment artifacts changed after selection')
  }
  return { builds, runnerBinary, pinnedApiImage }
}
