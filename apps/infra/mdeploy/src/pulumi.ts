/*
 * How a GCP stage deploys: Pulumi directly, with its state in the project it
 * deploys into.
 *
 * The AWS path spawns `sst`, and will keep doing that — its providers are
 * written against SST components. This path exists because of one thing SST
 * cannot do: keep state anywhere but S3, R2 or a local directory. Its `Home`
 * interface is unimplementable outside its own package (every method but
 * `Bootstrap` is unexported), and `LoadHome` is a three-case switch with
 * `default: invalid`. Pulumi's own backend takes `gs://`, so this driver gives a
 * GCP stage what the SST path cannot: no second cloud in the deploy path at all.
 *
 * The program runs inline rather than from a `Pulumi.yaml` — the stack is
 * TypeScript that already runs under this process's loader, and an inline
 * program keeps the engine from having to work out how to compile it. The cost
 * is that the program cannot read `process.env` for the stage's configuration,
 * which is why `gcpProgram` takes an environment instead.
 */

import { randomUUID } from 'node:crypto'
import { instanceFor } from 'naming'
import { gcpProgram, proxyArtifacts, type ProgramOutputs } from '../pulumi/program.ts'
import { publicHostsFor } from '../stack/api.ts'
import { runnerFleetFrom, userDomainFrom } from './stack-env.ts'
import {
  assertAuthorizationsConverge,
  authorizationsThroughGcloud,
  type LookupAuthorizations,
} from './dns-authorization.ts'
import { spawnWith, type RunCommand } from './upgrade-runners.ts'
import {
  GCP_ROLLOUT_COMMAND_TIMEOUT_MS,
  readProxyFleet,
  readProxyRevision,
  verifyGcpProxyRollout,
} from './gcp-proxy-rollout.ts'
import { verifyGcpReleaseArtifacts } from './gcp-release-artifacts.ts'
import { pauseStoppedGcpRunners, readStoppedRunnerSlots } from './gcp-runner-rollout.ts'
import { zoneIn } from '../stack/providers/gcp/index.ts'
import type { Identity } from 'mstage/identity'
import type { MstageConfig } from 'mstage/config'
import type { StoreBackend } from 'mstage/env'
import type { Scope } from 'mstage/scope'
import { windowFor } from './credential-window.ts'
import { PULUMI_GROUP, TEARDOWN_GROUPS, rolloutGroups } from './env.ts'
import type { DeployRequest, DeployTarget, Intent, ProxyReleaseState } from './deploy.ts'
import { componentTargets, deploymentComponents, type Components, type DeployedResource } from './components.ts'

/** What each intent is called while it runs, and which engine call performs it. */
const NARRATION: Record<Intent, string> = {
  deploy: 'deploying',
  diff: 'comparing',
  remove: 'removing',
  refresh: 'reconciling the state of',
}
type OperationOptions = { onOutput?: (output: string) => void; target?: string[]; targetDependents?: boolean }
const ACT: Record<Intent, (stack: PulumiStack, options: OperationOptions) => Promise<unknown>> = {
  deploy: (stack, options) => stack.up(options),
  diff: (stack, options) => stack.preview(options),
  remove: (stack, options) => stack.destroy(options),
  /*
   * What an interrupted run leaves behind, and the only way to clear it.
   *
   * Pulumi records an operation before it starts one and clears it when it
   * finishes; a driver killed in between leaves the record, and every later
   * run then opens with `2 pending operations from previous deployment` over
   * resources it calls unknown. The engine's own advice is a refresh, and
   * until this existed the only way to take it was a script outside the
   * repository holding the backend URL and the passphrase by hand.
   */
  refresh: (stack, options) => stack.refresh(options),
}

/**
 * Pulumi's progress spinner, which a log file has no use for.
 *
 * The engine writes it for a terminal — the intent, then a dot per tick, with
 * no newline — and a workflow log has nothing to overwrite. Worse, this driver
 * splits what it is handed into lines, so each dot arrives as a line of its
 * own: of one dev apply's 1546 lines, 987 were a single `.` and 20 were
 * `@ updating....`, so 65% of the output said only that time was passing.
 *
 * The intent is one word or several — an apply writes `@ updating`, a preview
 * writes `@ previewing update` — so the words are matched as a group. A pattern
 * cut to the apply's single word let every preview line through.
 *
 * Dropped rather than collapsed into one line, because the resource lines
 * around them already carry the heartbeat: the engine re-emits `creating (7s)`,
 * `creating (16s)`, `created (25s)` as an apply proceeds, which says both that
 * it is alive and what it is waiting on.
 */
const PROGRESS = /^(@ [a-z]+(?: [a-z]+)*\.*|\.+)$/

export class PulumiDeployError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'PulumiDeployError'
  }
}

/**
 * The passphrase Pulumi seals the state's secrets with.
 *
 * Kept in the stage's own store, like everything else a deploy needs, rather
 * than in a cloud key service: mstage already distributes per-stage secrets, and
 * a second mechanism for one value would be a second thing to bootstrap.
 */
const PASSPHRASE_KEY = 'PULUMI_CONFIG_PASSPHRASE'

const AUTOMATION = '@pulumi/pulumi/automation'

/** The part of the Automation API this uses, in the shape it already has. */
export type PulumiStack = {
  setAllConfig: (config: Record<string, { value: string; secret?: boolean }>) => Promise<void>
  up: (options: OperationOptions) => Promise<unknown>
  preview: (options: OperationOptions) => Promise<unknown>
  destroy: (options: { onOutput?: (output: string) => void }) => Promise<unknown>
  refresh: (options: { onOutput?: (output: string) => void }) => Promise<unknown>
  exportStack: () => Promise<{ deployment?: { resources?: DeployedResource[] } }>
}

export type StackFactory = (input: {
  projectName: string
  stackName: string
  program: () => Promise<ProgramOutputs>
  /** What the engine subprocess inherits: credentials, and the passphrase. */
  envVars: Record<string, string>
  /** `gs://<bucket>` — the same bucket mstage keeps this stage's store in. */
  backendUrl: string
  selectOnly?: boolean
}) => Promise<PulumiStack>

/**
 * The real Automation API, imported only when a GCP stage asks for it.
 *
 * Structural above and lazy here for the reason mstage loads the Google SDKs
 * lazily (`mstage/src/home.ts:44-49`): an AWS-only repository should not have to
 * carry the packages, and a test should be able to drive this without them.
 */
const createStack: StackFactory = async ({ projectName, stackName, program, envVars, backendUrl, selectOnly }) => {
  let automation: any
  try {
    // A constant rather than a literal: see the note in `pulumi/program.ts`.
    automation = await import(AUTOMATION)
  } catch (error) {
    throw new PulumiDeployError(
      'A GCP stage needs @pulumi/pulumi installed in apps/infra, and the `pulumi` CLI on PATH — ' +
        'the Automation API does not bundle the engine, it spawns that binary. ' +
        `Install both, or pass a factory to pulumiDeploy. (${(error as Error).message})`,
    )
  }
  const stack = { stackName, projectName, program }
  const workspace = {
    envVars,
    projectSettings: { name: projectName, runtime: 'nodejs', backend: { url: backendUrl } },
  }
  return selectOnly
    ? automation.LocalWorkspace.selectStack(stack, workspace)
    : automation.LocalWorkspace.createOrSelectStack(stack, workspace)
}

export type PulumiDeployInput = {
  intent?: Intent
  components?: Components
  config: Pick<MstageConfig, 'root'>
  scope: Scope
  /**
   * Cloud-neutral on purpose: this asks the two questions every identity
   * answers, and never for a credential. The GCP identity has nothing to hand
   * over — Application Default Credentials are a file the SDK re-reads — so a
   * driver that asked for a key triple could not be given one.
   */
  identity: Pick<Identity, 'assertUsableFor' | 'childEnvironment'>
  /** Where mstage keeps this stage's store, and where Pulumi keeps its state. */
  state: { bucket: string }
  /** The stage's configuration, handed to the program rather than exported. */
  stageEnvironment?: Record<string, string>
  log: (line: string) => void
  createStackWith?: StackFactory
  /**
   * Who answers what the project already holds for this stage's API host.
   *
   * Injected so the refusal can be exercised without a project: the default
   * shells out to `gcloud` with the credentials this deploy resolved.
   */
  lookupAuthorizations?: LookupAuthorizations
  stoppedRunnerSlots?: ReadonlySet<string>
  beforeProxyOpen?: () => Promise<void>
  proxyRelease?: DeployRequest['proxyRelease']
  legacyRollbackRequested?: boolean
  verifyArtifactsWith?: typeof verifyGcpReleaseArtifacts
  programWith?: typeof gcpProgram
  runWith?: RunCommand
  verifyRolloutWith?: typeof verifyGcpProxyRollout
}

/** Nothing but strings reaches a subprocess; an unset variable is not an empty one. */
const definedOnly = (environment: NodeJS.ProcessEnv): Record<string, string> =>
  Object.fromEntries(Object.entries(environment).filter((entry): entry is [string, string] => entry[1] !== undefined))

const releaseOutput = (value: unknown): ProxyReleaseState => {
  const state = value as Partial<ProxyReleaseState> | undefined
  if (
    !state ||
    ![state.marker, state.apiImage, state.runner, state.revision, state.fleet].every(
      (part) => typeof part === 'string' && part !== '',
    )
  )
    throw new Error('Pulumi state does not contain a complete proxy release')
  return state as ProxyReleaseState
}

export const pulumiDeploy = async ({
  intent = 'deploy',
  components = 'api+runner',
  config,
  scope,
  identity,
  state,
  stageEnvironment = {},
  log,
  createStackWith = createStack,
  lookupAuthorizations,
  stoppedRunnerSlots,
  beforeProxyOpen,
  proxyRelease,
  legacyRollbackRequested,
  verifyArtifactsWith = verifyGcpReleaseArtifacts,
  programWith = gcpProgram,
  runWith,
  verifyRolloutWith = verifyGcpProxyRollout,
}: PulumiDeployInput): Promise<number> => {
  deploymentComponents({ value: components, home: 'gcp', intent })
  /*
   * The project the stage declares, which is also what the Pulumi provider has
   * to be pointed at. Read from the one declaration rather than asked of the
   * credentials: mstage does not second-guess which tenant the resolved
   * credentials reach, and a GCP client cannot be built without a project
   * anyway (`mstage/src/config/load.ts`).
   */
  const project = scope.project
  if (!project) {
    throw new PulumiDeployError(
      `Stage "${scope.stage}" declares no project. A GCP stage declares it as project in mstage.config.json.`,
    )
  }
  // Nothing to check on GCP — Application Default Credentials refresh
  // themselves — but the AWS identity answers the same question, and a driver
  // that skipped it would be one place the two clouds differ for no reason.
  await identity.assertUsableFor(windowFor(intent))

  const { env: credentials } = await identity.childEnvironment()
  // The store last, so a stale export in this shell cannot shadow it: the point
  // of keeping configuration in one place is that it wins.
  const environment = definedOnly({ ...credentials, ...stageEnvironment })
  if (!environment[PASSPHRASE_KEY]?.trim()) {
    throw new PulumiDeployError(
      `${PASSPHRASE_KEY} is required — Pulumi seals the state's secrets with it. Generate 32 random bytes ` +
        "once and put them in this stage's store:\n" +
        `  openssl rand -base64 32 | npm run mstage env set -- --stage <stage> ${PASSPHRASE_KEY}\n` +
        'Never replace it afterwards: every secret already in the state was sealed with this value, and a ' +
        'new one leaves them permanently unreadable. See iam/README.md.',
    )
  }

  const app = scope.app as string
  const stage = scope.stage as string
  if (intent === 'deploy' && stoppedRunnerSlots?.has('Runner'))
    throw new PulumiDeployError('Start the primary GCP Runner before Apply so it can serve as canary')

  log(
    `${NARRATION[intent]} ${components === 'api+runner' ? 'every component' : components + ' only'} of ${app} stage ${stage} ` +
      `${intent === 'remove' ? 'from' : 'into'} ${project} (${scope.region}) with pulumi`,
  )

  /*
   * Asked before the engine is handed anything, because the answer decides
   * whether this apply can finish at all and the resources it would change
   * first are not free to change back.
   *
   * An apply only. A preview creates nothing, and a stage reads the same either
   * way — refusing the read would withhold the plan that shows the problem.
   * Skipped without a domain, which is a stage the engine is about to refuse
   * for that same reason, in its own words.
   */
  const domain = environment.STACK_DOMAIN
  if (intent === 'deploy' && domain && components === 'api+runner') {
    assertAuthorizationsConverge({
      app,
      stage,
      project,
      apiHost: publicHostsFor({ domain, dashboardDomain: environment.DASHBOARD_DOMAIN ?? null }).api,
      proxyDomain: environment.PROXY_DOMAIN ?? null,
      // This program is GCP's, whose edge serves the user domain's wildcard.
      appDomain: userDomainFrom(environment)?.domain ?? null,
      lookup: lookupAuthorizations ?? authorizationsThroughGcloud(spawnWith({ ...process.env, ...credentials })),
      log,
    })
  }

  const stoppedRunnerNames = stoppedRunnerSlots?.size
    ? runnerFleetFrom({ app, stage, environment })
        .filter(({ resourceName }) => stoppedRunnerSlots.has(resourceName))
        .map(({ controlPlaneRunnerName }) => controlPlaneRunnerName)
    : []
  const run = runWith ?? spawnWith({ ...process.env, ...credentials }, GCP_ROLLOUT_COMMAND_TIMEOUT_MS)
  const beforeApply =
    intent === 'deploy' && beforeProxyOpen
      ? async () => {
          if (stoppedRunnerNames.length) {
            const adminKey = environment.ADMIN_API_KEY
            if (!domain || !adminKey)
              throw new PulumiDeployError('GCP rollout holds require the stage API domain and admin key')
            const { api } = publicHostsFor({ domain, dashboardDomain: environment.DASHBOARD_DOMAIN ?? null })
            await pauseStoppedGcpRunners({
              names: stoppedRunnerNames,
              apiUrl: `https://${api}`,
              adminKey,
              regionId: environment.DEFAULT_REGION_ID ?? 'us',
              log,
            })
          }
          await beforeProxyOpen()
        }
      : undefined

  const stack = await createStackWith({
    projectName: app,
    stackName: stage,
    program: programWith({
      app,
      stage,
      region: scope.region,
      project,
      zone: scope.zone,
      environment,
      stoppedRunnerSlots,
      holdAttempt: intent === 'deploy' && stoppedRunnerNames.length ? randomUUID() : undefined,
      proxyReleaseMarker: proxyRelease?.marker,
      beforeApply,
      prepareRelease:
        intent === 'deploy' || intent === 'diff'
          ? async ({ apiImage, runner, preview }) => {
              const selected = verifyArtifactsWith({ run, root: config.root, apiImage, runner })
              if (!preview) await proxyRelease?.check?.(proxyArtifacts(selected))
              if (!selected.legacy) return selected
              if (preview) return { ...selected, legacyHoldIds: {} }
              const adminKey = environment.ADMIN_API_KEY
              if (
                !legacyRollbackRequested ||
                !environment.OUTBOUND_PROXY_REGISTRY_KEYS?.trim() ||
                !domain ||
                !adminKey
              ) {
                throw new PulumiDeployError(
                  'Close admission on a compatible release and keep the keyring before selecting legacy artifacts',
                )
              }
              const zone = zoneIn(scope.region!, scope.zone)
              const { api } = publicHostsFor({ domain, dashboardDomain: environment.DASHBOARD_DOMAIN ?? null })
              const apiUrl = `https://${api}`
              const ensureDowngradeReady = async () => {
                const response = await fetch(`${apiUrl}/api/admin/runners/proxy-downgrade-readiness`, {
                  headers: { Authorization: `Bearer ${adminKey}`, 'Cache-Control': 'no-cache' },
                  redirect: 'error',
                  signal: AbortSignal.timeout(10_000),
                })
                if (response.status !== 204 || response.headers.get('x-boxlite-proxy-downgrade-contract') !== 'v1') {
                  throw new PulumiDeployError(
                    `The compatible API did not confirm closed admission and settled V2 ownership (HTTP ${response.status})`,
                  )
                }
              }
              await ensureDowngradeReady()
              await verifyRolloutWith({
                app,
                stage,
                project,
                region: scope.region!,
                zone,
                environment,
                run,
                log,
                apiOnly: true,
              })
              const observed = readStoppedRunnerSlots({
                fleet: runnerFleetFrom({ app, stage, environment }),
                project,
                zone,
                run,
              })
              if (
                observed.size !== (stoppedRunnerSlots?.size ?? 0) ||
                [...observed].some((slot) => !stoppedRunnerSlots?.has(slot))
              ) {
                throw new PulumiDeployError('GCP Runner power states changed before the rollback handoff')
              }
              await ensureDowngradeReady()
              const legacyHoldIds = await pauseStoppedGcpRunners({
                names: stoppedRunnerNames,
                apiUrl,
                adminKey,
                regionId: environment.DEFAULT_REGION_ID?.trim() || 'us',
                log,
                legacy: true,
              })
              return { ...selected, legacyHoldIds }
            }
          : undefined,
      cwd: config.root,
    }),
    /*
     * The whole stage environment, not only the credentials and the passphrase.
     * The engine spawns a provider plugin per provider, and those are the
     * processes that read `CLOUDFLARE_API_TOKEN` — narrowing this to what the
     * CLI itself needs would leave the DNS record unwritable.
     */
    envVars: environment,
    backendUrl: `gs://${state.bucket}`,
    ...(components === 'api+runner' ? {} : { selectOnly: true }),
  })

  // Exported state can contain secrets: inspect identities/labels only and never log the payload.
  const targets =
    components === 'api+runner'
      ? undefined
      : componentTargets({
          components,
          app,
          stage,
          environment,
          resources: (await stack.exportStack()).deployment?.resources ?? [],
        })
  if (targets) log(`pulumi targets: ${targets.join(', ')}`)

  // The provider's coordinates as stack configuration rather than as
  // environment: an inline program is not a subprocess, so what the engine is
  // told is what it uses.
  await stack.setAllConfig({
    'gcp:project': { value: project },
    'gcp:region': { value: scope.region },
  })

  const onOutput = (output: string) => {
    for (const line of output.split('\n')) {
      const text = line.trim()
      if (!text || PROGRESS.test(text)) continue
      // The line as written, not trimmed: the engine's indentation is what
      // distinguishes a resource from the diagnostic block that follows it.
      log(line)
    }
  }
  try {
    if (stoppedRunnerNames.length)
      log(`==> excluding stopped GCP Runners from this rollout: ${stoppedRunnerNames.join(', ')}`)
    const result = await ACT[intent](stack, { onOutput, ...(targets ? { target: targets, targetDependents: false } : {}) })
    if (proxyRelease?.record) {
      const output = result as { outputs?: { proxyRelease?: { value?: unknown } } }
      await proxyRelease.record(releaseOutput(output.outputs?.proxyRelease?.value))
    }
    return 0
  } catch (error) {
    // The engine already printed what failed; this says which stage it was, so
    // a workflow log that scrolled past the failure still names it.
    log(`pulumi ${intent} failed for ${app} stage ${stage}: ${(error as Error).message}`)
    return 1
  }
}

export type GcpTargetInput = {
  config: Pick<MstageConfig, 'root'>
  scope: Scope
  identity: PulumiDeployInput['identity']
  /** Where this stage's configuration is read from, carried for the caller. */
  backend: StoreBackend
  /**
   * Asked at deploy time rather than resolved when the target is built. It is a
   * lookup against the bootstrap record, and a usage error should not spend one.
   */
  stateBucket: () => Promise<string>
  createStackWith?: StackFactory
}

/**
 * A GCP stage, as one bundle.
 *
 * Two groups rather than one: the stage's own configuration, and the passphrase
 * Pulumi opens its state with. The SST path has no equivalent, which is exactly
 * why the group list belongs to the target instead of to whoever fetches it.
 */
export const gcpTarget = ({
  config,
  scope,
  identity,
  backend,
  stateBucket,
  createStackWith,
}: GcpTargetInput): DeployTarget => {
  // Both applies and the in-between check must use one fleet observation.
  let rollout: Promise<ReadonlySet<string>> | undefined
  const pinnedArtifacts = new Map<string, ReturnType<typeof verifyGcpReleaseArtifacts>>()
  const verifyArtifactsWith: typeof verifyGcpReleaseArtifacts = (selection) => {
    const key = JSON.stringify([selection.apiImage, selection.runner.tarballUrl])
    const pinned = pinnedArtifacts.get(key) ?? verifyGcpReleaseArtifacts(selection)
    pinnedArtifacts.set(key, pinned)
    return pinned
  }
  const selectRollout = async (stageEnvironment: Record<string, string> = {}): Promise<ReadonlySet<string>> => {
    const { app, stage, project, region, zone } = scope
    if (!app || !stage || !project || !region)
      throw new Error('GCP Runner rollout requires a stage, project and region')
    const fleet = runnerFleetFrom({ app, stage, environment: stageEnvironment })
    const { env } = await identity.childEnvironment()
    return readStoppedRunnerSlots({
      fleet,
      project,
      zone: zoneIn(region, zone),
      run: spawnWith({ ...process.env, ...env }, GCP_ROLLOUT_COMMAND_TIMEOUT_MS),
    })
  }
  return {
    cloud: 'gcp',
    engine: 'pulumi',
    backend,
    // The passphrase on either intent: a teardown still has to open the state to
    // destroy what it describes.
    environmentGroups: (intent, declaration) => [
      ...(intent === 'remove' ? TEARDOWN_GROUPS : rolloutGroups(declaration)),
      PULUMI_GROUP,
    ],

    async readProxyRelease({ stageEnvironment: environment = {} }, underLock = false): Promise<ProxyReleaseState> {
      const { app, stage, project, region, zone } = scope
      if (!app || !stage || !project || !region) throw new Error('Proxy admission requires a GCP deployment scope')
      const key = { app, stage }
      const assertIdle = async () => {
        if (!underLock && (await backend.state.readLock(key)))
          throw new Error('Pulumi stage is locked; check its holder before retrying admission')
      }
      await assertIdle()
      const bytes = await backend.state.readCheckpoint(key)
      const state = bytes && JSON.parse(bytes.toString('utf8'))
      const deployment = state?.checkpoint?.latest
      const pending = deployment?.pending_operations
      if (
        state?.version !== 3 ||
        !Array.isArray(deployment?.resources) ||
        (pending != null && (!Array.isArray(pending) || pending.length !== 0))
      )
        throw new Error('Pulumi deployment state needs reconciliation before resuming proxy admission')
      const root = deployment.resources.find((resource: { type?: string }) => resource.type === 'pulumi:pulumi:Stack')
      const saved = releaseOutput(root?.outputs?.proxyRelease)
      const { env } = await identity.childEnvironment()
      const run = spawnWith({ ...process.env, ...env }, GCP_ROLLOUT_COMMAND_TIMEOUT_MS)
      const coordinates = [`--project=${project}`, `--region=${region}`]
      const serving = readProxyRevision(run, instanceFor({ ...key, artifact: 'api' }), coordinates)
      if (serving.marker !== saved.marker || serving.apiImage !== saved.apiImage || serving.revision !== saved.revision)
        throw new Error('The serving Cloud Run revision does not match the recorded proxy release')
      const fleet = readProxyFleet(run, { ...key, environment, stoppedRunnerSlots: await selectRollout(environment) }, [
        `--project=${project}`,
        `--location=${zoneIn(region, zone)}`,
      ])
      await assertIdle()
      if (fleet !== saved.fleet)
        throw new Error('The serving Runner policy revisions do not match the recorded release')
      return saved
    },

    async verifyProxyRollout({ stageEnvironment = {}, log }) {
      const { app, stage, project, region, zone } = scope
      if (!app || !stage || !project || !region)
        throw new Error('GCP proxy rollout requires a stage, project and region')
      const { env } = await identity.childEnvironment()
      rollout ??= selectRollout(stageEnvironment)
      const stoppedRunnerSlots = await rollout
      const observed = await selectRollout(stageEnvironment)
      if (
        !stoppedRunnerSlots ||
        observed.size !== stoppedRunnerSlots.size ||
        [...observed].some((slot) => !stoppedRunnerSlots.has(slot))
      ) {
        throw new Error('GCP Runner power states changed during proxy rollout')
      }
      return verifyGcpProxyRollout({
        app,
        stage,
        project,
        region,
        zone: zoneIn(region, zone),
        environment: stageEnvironment,
        stoppedRunnerSlots,
        run: spawnWith({ ...process.env, ...env }),
        log,
      })
    },

    async run({
      intent = 'deploy',
      components,
      stageEnvironment,
      beforeProxyOpen,
      proxyRelease,
      legacyRollbackRequested,
      log,
    }: DeployRequest): Promise<number> {
      let stoppedRunnerSlots: ReadonlySet<string> | undefined
      if (intent === 'deploy') {
        rollout ??= selectRollout(stageEnvironment)
        stoppedRunnerSlots = await rollout
      } else if (intent === 'diff') {
        const stopped = await selectRollout(stageEnvironment)
        stoppedRunnerSlots = new Set([...stopped].filter((slot) => slot !== 'Runner'))
      }
      return pulumiDeploy({
        intent,
        components,
        config,
        scope,
        identity,
        state: { bucket: await stateBucket() },
        stageEnvironment,
        stoppedRunnerSlots,
        beforeProxyOpen,
        proxyRelease,
        legacyRollbackRequested,
        verifyArtifactsWith,
        log,
        ...(createStackWith ? { createStackWith } : {}),
      })
    },
  }
}
