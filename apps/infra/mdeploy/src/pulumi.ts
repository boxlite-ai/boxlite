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

import { gcpProgram, type ProgramOutputs } from '../pulumi/program.ts'
import { runnerZonesFromState } from '../stack/providers/gcp/runner-zones.ts'
import { publicHostsFor } from '../stack/api.ts'
import { runnerNamePrefix, runnerPolicyBatches, type RunnerSlot } from '../stack/runners.ts'
import { runnerFleetFrom, userDomainFrom } from './stack-env.ts'
import {
  assertAuthorizationsConverge,
  authorizationsThroughGcloud,
  type LookupAuthorizations,
} from './dns-authorization.ts'
import { spawnWith, type RunCommand } from './upgrade-runners.ts'
import { runnerPolicyCompliant } from './runner-outbound-installation.ts'
import { ENROLLED_RUNNER_POLICY } from '../stack/runner-enrollment.ts'
import type { Identity } from 'mstage/identity'
import type { MstageConfig } from 'mstage/config'
import type { StoreBackend } from 'mstage/env'
import type { Scope } from 'mstage/scope'
import { windowFor } from './credential-window.ts'
import { PULUMI_GROUP, TEARDOWN_GROUPS, rolloutGroups } from './env.ts'
import type { DeployRequest, DeployTarget, Intent } from './deploy.ts'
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
  exportStack: () => Promise<{ deployment?: { manifest?: unknown; resources?: StackResource[]; pending_operations?: { resource: DeployedResource }[] } }>
}

type StackResource = DeployedResource & {
  inputs?: { osPolicies?: { id: string; description?: string }[]; triggers?: unknown[] }
  outputs?: { revisionId?: string }
}

const resourceName = ({ urn }: StackResource) => urn.split('::').at(-1) ?? ''

function planRunnerRollout({
  resources,
  environment,
  app,
  stage,
  project,
  zone,
  region,
  run,
  log,
}: {
  resources: StackResource[]
  environment: NodeJS.ProcessEnv
  app: string
  stage: string
  project: string
  zone: string
  region: string
  run: RunCommand
  log: (line: string) => void
}) {
  const desired = runnerFleetFrom({ environment, app, stage })
  const managed = new Set(
    resources
      .filter((resource) => resource.type === 'gcp:compute/instance:Instance' && !resource.delete)
      .map(resourceName)
      .filter((name) => /^Runner(?:-runner-[1-9][0-9]*)?$/.test(name)),
  )
  const stopped = new Set<string>()
  if (managed.size === 0) {
    return { fleet: desired, stopped, zones: new Map(desired.map(slot => [slot.resourceName, zone])) }
  }
  const lastSlot = Math.max(desired.length, ...[...managed].map((name) => Number(name.split('-').at(-1)) || 1))
  const fleet = runnerFleetFrom({ environment: { ...environment, RUNNERS: String(lastSlot) }, app, stage }).filter(
    ({ resourceName }, index) => index < desired.length || managed.has(resourceName),
  )
  const zones = runnerZonesFromState({ app, stage, region, fleet, defaultZone: zone, resources })
  const locations = [...new Set([...managed].map(name => zones.get(name)!))].join(',')

  const prefix = runnerNamePrefix({ app, stage })
  const listing = run('gcloud', [
    'compute',
    'instances',
    'list',
    `--project=${project}`,
    `--zones=${locations}`,
    `--filter=name~^${prefix}`,
    '--format=json(name,status)',
  ])
  if (!listing.ok) throw new PulumiDeployError(`Could not read GCP Runner power states in ${project}/${locations}`)
  const states = new Map(
    (JSON.parse(listing.stdout) as { name: string; status: string }[]).map(({ name, status }) => [name, status]),
  )
  const omitted: string[] = []
  for (const [index, slot] of fleet.entries()) {
    if (managed.has(slot.resourceName) && states.get(slot.nameTag) === 'TERMINATED') {
      stopped.add(slot.resourceName)
    } else if (index >= desired.length) {
      omitted.push(slot.resourceName)
    }
  }
  if (omitted.length) {
    throw new PulumiDeployError(
      `RUNNERS would remove managed GCP Runner slots: ${omitted.join(', ')}. Reconcile the stage inventory before applying.`,
    )
  }
  if (stopped.size === fleet.length) throw new PulumiDeployError('All managed GCP Runners are stopped')
  if (stopped.has('Runner'))
    throw new PulumiDeployError('Start the primary GCP Runner before Apply so it can serve as canary')
  if (stopped.size) log(`RUNNERS retains stopped GCP Runner slots for this Apply: ${[...stopped].join(', ')}`)
  return { fleet, stopped, zones }
}

function runnerPolicyRetriesFor({
  resources,
  fleet,
  stopped,
  app,
  stage,
  project,
  zones,
  run,
  log,
}: {
  resources: StackResource[]
  fleet: RunnerSlot[]
  stopped: ReadonlySet<string>
  app: string
  stage: string
  project: string
  zones: ReadonlyMap<string, string>
  run?: RunCommand
  log: (line: string) => void
}) {
  const runId = process.env.GITHUB_RUN_ID ?? ''
  const attempt = Number(process.env.GITHUB_RUN_ATTEMPT)
  const retry =
    /^[1-9][0-9]*$/.test(runId) && Number.isSafeInteger(attempt) && attempt > 1 ? `${runId}:${attempt}` : undefined
  const assignments = new Map(
    resources
      .filter(({ type }) => type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment')
      .map((resource) => [resourceName(resource), resource]),
  )
  const fences = new Map(
    resources.filter(({ type }) => type === 'command:local:Command').map((resource) => [resourceName(resource), resource]),
  )
  const markers = new Map<string, string>()
  for (const batch of runnerPolicyBatches({ app, stage }, fleet, slot => zones.get(slot.resourceName)!)) {
    const assignment = assignments.get(batch.resourceName)
    const binaryPolicy = assignment?.inputs?.osPolicies?.find(
      ({ id }) => id === 'runner-binary' || id === ENROLLED_RUNNER_POLICY,
    )
    const description = binaryPolicy?.description ?? ''
    const previous = /^BoxLite installation recheck ([1-9][0-9]*:[1-9][0-9]*)$/.exec(description)?.[1]
    const pending = fences.get(`${batch.resourceName}FenceOutbound`)?.inputs?.triggers?.[1]
    const revision = assignment?.outputs?.revisionId
    if (typeof pending === 'string' && /^[1-9][0-9]*:[1-9][0-9]*$/.test(pending) && pending !== previous) {
      // The Cloud fence was recorded before Pulumi finished writing the assignment.
      markers.set(batch.resourceName, pending)
      continue
    }
    // Carry the applied marker forward so another release does not undo the recheck.
    if (previous) markers.set(batch.resourceName, previous)
    if (
      retry &&
      run &&
      revision &&
      batch.hosts.some(
        ({ nameTag, resourceName }) =>
          !stopped.has(resourceName) &&
          runnerPolicyCompliant(run, nameTag, {
            name: batch.name,
            revision,
            project,
            zone: batch.zone,
            binaryPolicyId: binaryPolicy?.id,
          }) === false,
      )
    ) {
      log(`Rechecking Runner installation through a fresh OS Config rollout for ${batch.name}`)
      markers.set(batch.resourceName, retry)
    }
  }
  return markers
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
  const args = { stackName, projectName, program }
  const workspace = {
    envVars,
    projectSettings: { name: projectName, runtime: 'nodejs', backend: { url: backendUrl } },
  }
  const stack = await (selectOnly
    ? automation.LocalWorkspace.selectStack(args, workspace)
    : automation.LocalWorkspace.createOrSelectStack(args, workspace))
  return {
    // Automation's exportStack adds --show-secrets. Inventory needs only public resource fields.
    exportStack: async () => {
      const workspace = stack.workspace
      const result = await workspace.pulumiCommand.run(
        ['stack', 'export', '--stack', stackName],
        workspace.workDir,
        workspace.envVars,
      )
      return JSON.parse(result.stdout)
    },
    setAllConfig: (config) => stack.setAllConfig(config),
    up: (options) => stack.up(options),
    preview: (options) => stack.preview(options),
    destroy: (options) => stack.destroy(options),
    refresh: (options) => stack.refresh(options),
  }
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
  programWith?: typeof gcpProgram
  runReportCommand?: RunCommand
  /**
   * Who answers what the project already holds for this stage's API host.
   *
   * Injected so the refusal can be exercised without a project: the default
   * shells out to `gcloud` with the credentials this deploy resolved.
   */
  lookupAuthorizations?: LookupAuthorizations
}

/** Nothing but strings reaches a subprocess; an unset variable is not an empty one. */
const definedOnly = (environment: NodeJS.ProcessEnv): Record<string, string> =>
  Object.fromEntries(Object.entries(environment).filter((entry): entry is [string, string] => entry[1] !== undefined))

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
  programWith = gcpProgram,
  runReportCommand,
  lookupAuthorizations,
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

  const runnerPolicyRetries = new Map<string, string>()
  const stoppedRunnerSlots = new Set<string>()
  let runnerFleet: RunnerSlot[] | undefined
  const stack: PulumiStack = await createStackWith({
    projectName: app,
    stackName: stage,
    program: programWith({
      app,
      stage,
      region: scope.region,
      project,
      zone: scope.zone,
      // Read inside the inline program so an apply observes state under its stack lock.
      readResources: async () => {
        const { deployment } = await stack.exportStack()
        if (deployment?.pending_operations?.some(({ resource }) =>
          /::gcp:compute\/(?:instance:Instance::Runner|disk:Disk::RunnerData)(?:-runner-[0-9]+)?$/.test(resource.urn)
        )) {
          throw new PulumiDeployError('Reconcile pending runner VM or disk operations before selecting runner zones')
        }
        // A newly initialized Pulumi stack exports a manifest without a resources field.
        if (deployment?.manifest && deployment.resources === undefined) return []
        if (!Array.isArray(deployment?.resources)) throw new PulumiDeployError('Cannot read runner placement from stack state')
        return deployment.resources
      },
      components,
      environment,
      runnerPolicyRetries,
      stoppedRunnerSlots,
      resolveRunnerFleet: () => runnerFleet,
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

  const onOutput = (output: string) => {
    for (const line of output.split('\n')) {
      const text = line.trim()
      if (!text || PROGRESS.test(text)) continue
      // The line as written, not trimmed: the engine's indentation is what
      // distinguishes a resource from the diagnostic block that follows it.
      log(line)
    }
  }
  const runnerRollout = components !== 'api' && (intent === 'deploy' || intent === 'diff')
  const resources =
    runnerRollout || components !== 'api+runner' ? ((await stack.exportStack()).deployment?.resources ?? []) : []
  const reportFailure = (error: unknown) => {
    log(`pulumi ${intent} failed for ${app} stage ${stage}: ${(error as Error).message}`)
    return 1
  }
  try {
    if (runnerRollout) {
      const run = runReportCommand ?? spawnWith({ ...process.env, ...credentials })
      const zone = scope.zone ?? `${scope.region}-a`
      const { fleet, stopped, zones } = planRunnerRollout({
        resources, environment, app, stage, project, zone, region: scope.region, run, log,
      })
      runnerFleet = fleet
      for (const name of stopped) stoppedRunnerSlots.add(name)
      for (const [batch, marker] of runnerPolicyRetriesFor({
        resources,
        fleet,
        stopped,
        app,
        stage,
        project,
        zones,
        run: intent === 'deploy' ? run : undefined,
        log,
      }))
        runnerPolicyRetries.set(batch, marker)
    }
  } catch (error) {
    return reportFailure(error)
  }
  const targets =
    components === 'api+runner'
      ? undefined
      : componentTargets({
          components,
          app,
          stage,
          environment,
          resources,
          runnerPlan: runnerFleet ? { fleet: runnerFleet, stopped: stoppedRunnerSlots } : undefined,
        })
  try {
    // Inline programs use the engine's provider configuration.
    await stack.setAllConfig({
      'gcp:project': { value: project },
      'gcp:region': { value: scope.region },
    })
    if (targets) log(`pulumi targets: ${targets.join(', ')}`)
    await ACT[intent](stack, { onOutput, ...(targets ? { target: targets, targetDependents: false } : {}) })
    return 0
  } catch (error) {
    // The engine already printed what failed; this says which stage it was, so
    // a workflow log that scrolled past the failure still names it.
    return reportFailure(error)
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
  runReportCommand?: RunCommand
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
  runReportCommand,
}: GcpTargetInput): DeployTarget => ({
  cloud: 'gcp',
  engine: 'pulumi',
  backend,
  // The passphrase on either intent: a teardown still has to open the state to
  // destroy what it describes.
  environmentGroups: (intent, declaration) => [
    ...(intent === 'remove' ? TEARDOWN_GROUPS : rolloutGroups(declaration)),
    PULUMI_GROUP,
  ],

  async run({ intent, components, stageEnvironment, log }: DeployRequest): Promise<number> {
    return pulumiDeploy({
      intent,
      components,
      config,
      scope,
      identity,
      state: { bucket: await stateBucket() },
      stageEnvironment,
      log,
      ...(createStackWith ? { createStackWith } : {}),
      runReportCommand,
    })
  },
})
