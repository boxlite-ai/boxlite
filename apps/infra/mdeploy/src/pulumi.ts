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
import { publicHostsFor } from '../stack/api.ts'
import { userDomainFrom } from './stack-env.ts'
import {
  assertAuthorizationsConverge,
  authorizationsThroughGcloud,
  type LookupAuthorizations,
} from './dns-authorization.ts'
import { sleepSeconds, spawnWith, verifyReleaseReports, waitForPolicyCompliance, type RunCommand } from './upgrade-runners.ts'
import { verifyLiveRunnerInventory } from './gcp-runner-inventory.ts'
import { isDeepStrictEqual } from 'node:util'
import { randomUUID } from 'node:crypto'
import { grantUrn, manualRunnerBoot, usesStagedAgent, type ManualPolicy, type RunnerPhase } from '../stack/providers/gcp/runner-startup.ts'
import { stageManagedAgents } from './runner-build.ts'
import type { ResolvedRunnerBinary } from '../stack/runner-binary.ts'
import { releaseRunner } from '../stack/runner-registry.ts'
import type { Identity } from 'mstage/identity'
import type { MstageConfig } from 'mstage/config'
import type { StoreBackend } from 'mstage/env'
import type { Scope } from 'mstage/scope'
import { windowFor } from './credential-window.ts'
import { PULUMI_GROUP, TEARDOWN_GROUPS, rolloutGroups } from './env.ts'
import type { DeployRequest, DeployTarget, Intent } from './deploy.ts'
import {
  componentTargets, deploymentComponents, installedRunnerSelector, readRunnerState, runnerInventory,
  runnerStartupPlan, verifyRunnerPolicyRevisions, type LookupPolicyRevision, type Components, type DeployedResource,
} from './components.ts'

/** What each intent is called while it runs, and which engine call performs it. */
const NARRATION: Record<Intent, string> = {
  deploy: 'deploying',
  diff: 'comparing',
  remove: 'removing',
  refresh: 'reconciling the state of',
}
type OperationOptions = { message?: string; onOutput?: (output: string) => void; target?: string[]; targetDependents?: boolean }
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
  info: (showSecrets: boolean) => Promise<{ message?: string; result?: string } | undefined>
  setAllConfig: (config: Record<string, { value: string; secret?: boolean }>) => Promise<void>
  up: (options: OperationOptions) => Promise<unknown>
  preview: (options: OperationOptions) => Promise<unknown>
  destroy: (options: { onOutput?: (output: string) => void }) => Promise<unknown>
  refresh: (options: { onOutput?: (output: string) => void }) => Promise<unknown>
  exportStack: () => Promise<{ deployment?: { manifest?: unknown; resources?: DeployedResource[]; pending_operations?: { resource: DeployedResource }[] } }>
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

type ManualBatch = ManualPolicy & {
  rolloutPolicies?: ManualPolicy['osPolicies']
  name: string
  zone: string
  revision: string
  waitForCompliance: (revision: string) => void
}
export type PulumiDeployInput = {
  stageAgents?: typeof stageManagedAgents
  manual?: { binary: ResolvedRunnerBinary; batches: ManualBatch[]; batchesWithGrant: ManualBatch[] }
  waitForCompliance?: typeof waitForPolicyCompliance
  runGcloud?: RunCommand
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
  /**
   * Who answers what the project already holds for this stage's API host.
   *
   * Injected so the refusal can be exercised without a project: the default
   * shells out to `gcloud` with the credentials this deploy resolved.
   */
  lookupPolicyRevision?: LookupPolicyRevision
  lookupAuthorizations?: LookupAuthorizations
}

/** Nothing but strings reaches a subprocess; an unset variable is not an empty one. */
const definedOnly = (environment: NodeJS.ProcessEnv): Record<string, string> =>
  Object.fromEntries(Object.entries(environment).filter((entry): entry is [string, string] => entry[1] !== undefined))

export const pulumiDeploy = async ({
  intent = 'deploy',
  components = 'api+runner',
  manual,
  stageAgents = stageManagedAgents,
  config,
  scope,
  identity,
  state,
  stageEnvironment = {},
  log,
  createStackWith = createStack,
  programWith = gcpProgram,
  lookupAuthorizations,
  lookupPolicyRevision,
  runGcloud,
  waitForCompliance = waitForPolicyCompliance,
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

  const gcloud = runGcloud ?? spawnWith({ ...process.env, ...credentials })
  const livePolicyRevision: LookupPolicyRevision = lookupPolicyRevision ?? ((name, location) => {
    const result = gcloud('gcloud', [
      'compute', 'os-config', 'os-policy-assignments', 'describe', name,
      `--project=${project}`, `--location=${location}`, '--format=value(revisionId)',
    ])
    if (!result.ok) throw new Error(`Could not read OS Config revision for ${name} in ${location}`)
    return result.stdout.trim()
  })
  const readResources = async () => {
    const { deployment } = await stack.exportStack()
    if (components !== 'api' && deployment?.pending_operations?.some(({ resource }) =>
      /::gcp:compute\/(?:instance:Instance::Runner|disk:Disk::RunnerData)(?:-runner-[0-9]+)?$/.test(resource.urn)
    )) {
      throw new PulumiDeployError('Reconcile pending runner VM or disk operations before selecting runner zones')
    }
    // A newly initialized Pulumi stack exports a manifest without a resources field.
    if (deployment?.manifest && deployment.resources === undefined) return []
    if (!Array.isArray(deployment?.resources)) throw new PulumiDeployError('Cannot read runner placement from stack state')
    return deployment.resources
  }
  const programInput = {
    app, stage, project, components, environment, readResources,
    region: scope.region, zone: scope.zone, cwd: config.root,
  }
  type Step =
    | { phase: 'confirm'; targets: string[]; batch: ManualBatch }
    | { phase: 'confirm-startup' | 'retire-grant'; targets: string[]; batch?: never }
    | { phase: 'policy'; targets: string[]; batch?: ManualBatch }
    | { phase: Exclude<RunnerPhase, 'policy' | 'confirm-startup' | 'retire-grant'>; targets?: string[]; batch?: never }
  const rolloutRevisions = new Map<ManualBatch, string>()
  function assignment(resources: DeployedResource[], batch: Pick<ManualBatch, 'resourceName' | 'name' | 'zone'>) {
    const urn = `urn:pulumi:${stage}::${app}::gcp:osconfig/osPolicyAssignment:OsPolicyAssignment::${batch.resourceName}`
    const resource = resources.find(r => !r.delete && r.urn === urn)
    if (resource?.outputs?.name?.split('/').at(-1) !== batch.name || resource?.outputs?.location !== batch.zone ||
        !resource?.outputs?.revisionId) {
      throw new PulumiDeployError(`Missing checkpoint revision for ${batch.zone}/${batch.name}; reconcile the stage`)
    }
    return { urn, revision: resource.outputs.revisionId }
  }
  type DeploymentPlan = {
    steps: Step[]
    legacy: string[]
    preserveStartup?: ReadonlySet<string>
    runner?: ReturnType<typeof readRunnerState>
  }

  const startupScript = components === 'runner' && manual ? 'installer-only' : { project }
  function planDeployment(resources: DeployedResource[]): DeploymentPlan {
    const current = { app, stage, environment, resources }
    if (components === 'api') {
      return { steps: [{ phase: 'api', targets: componentTargets({ ...current, components }) }], legacy: [] }
    }
    const runner = components === 'runner' ? readRunnerState(current) : undefined
    const { legacy, desiredVMs, hasExisting, preserveStartup } =
      runnerStartupPlan(runner ?? runnerInventory(current), startupScript, log)
    if (runner) return { steps: runnerSteps(runner, legacy), runner, legacy, preserveStartup }

    const steps: Step[] = legacy.length ? [{ phase: 'adopt', targets: legacy }] : []
    if (intent === 'diff' || !hasExisting) steps.push({ phase: 'full' })
    else steps.push({ phase: 'full-policy' }, { phase: 'boot', targets: [...desiredVMs, grantUrn(app, stage) + '*'] })
    return { steps, legacy, preserveStartup }
  }

  function runnerSteps(runner: ReturnType<typeof readRunnerState>, legacy: string[]): Step[] {
    const { policyTargets, bootTargets } = runner
    if (!manual) {
      // A preview cannot advance the checkpoint. Include every old grant consumer in its final step.
      return [
        { phase: 'policy', targets: [...policyTargets, ...legacy] },
        { phase: 'boot', targets: intent === 'diff' ? [...new Set([...policyTargets, ...bootTargets])] : bootTargets },
      ]
    }
    // The first policy update can create the grant. Plan the same batches on both sides of that write.
    const keepGrant = manual.batches.some(usesStagedAgent)
    const needsGrant = runner.hasGrant || keepGrant
    const selected = needsGrant ? manual.batchesWithGrant : manual.batches
    const batches = selected.map(batch => ({ batch, urn: assignment(runner.policies, batch).urn }))
    const grant = runner.grant + '*'
    const targets = [...batches.map(({ urn }) => urn), grant]
    if (!batches.length || JSON.stringify(targets) !== JSON.stringify(policyTargets)) {
      throw new PulumiDeployError('Live Runner batches differ from the stage checkpoint; reconcile the fleet through mdeploy')
    }
    const confirmations = batches.flatMap(({ batch, urn }): Step[] => batch.rolloutPolicies
      ? [{ phase: 'confirm', batch, targets: [urn] }] : [])
    // A host can fetch its old GCS script before publication and start the download afterwards.
    const deferGrant = needsGrant && manual.binary.transport === 'https'
    if (deferGrant && confirmations.length !== batches.length) {
      throw new PulumiDeployError('Every batch must confirm startup before removing Runner artifact access')
    }
    const steps: Step[] = [
      ...batches.map(({ batch, urn }, i): Step => ({
        phase: 'policy', batch, targets: [urn, grant, ...(i === 0 ? legacy : [])],
      })),
      { phase: 'boot', targets: deferGrant ? bootTargets.filter(target => target !== grant) : bootTargets },
      ...confirmations,
    ]
    if (deferGrant && !keepGrant) steps.push({ phase: 'retire-grant', targets: [runner.grant] })
    return steps
  }

  // Combined updates may change the fleet. Select the final policy targets from the published checkpoint.
  function retirementPlan(runner: ReturnType<typeof readRunnerState>, preserveStartup?: ReadonlySet<string>): DeploymentPlan {
    const steps: Step[] = []
    const stillNeeded = runner.policies.some(policy => policy.dependencies?.includes(runner.grant)) ||
      runner.instances.some(vm => preserveStartup?.has(vm.urn) && vm.dependencies?.includes(runner.grant))
    if (runner.hasGrant && !stillNeeded && installedRunnerSelector(runner).kind === 'release') {
      steps.push({ phase: 'confirm-startup', targets: runner.policies.map(p => p.urn) },
        { phase: 'retire-grant', targets: [runner.grant] })
    }
    return { steps, runner, legacy: [] }
  }

  let afterBoot: Step[] = []
  const beforeStartup = new Map<string, string>()
  const pins = environment.BOXLITE_RELEASE_DIGESTS
  const independentRunner = intent === 'deploy' && Boolean(pins && JSON.parse(pins).runner?.tag)
  type RunnerFleet = ReturnType<typeof readRunnerState>
  const readFleet = async () => readRunnerState({ app, stage, environment, resources: await readResources() })
  const compliance = { project, osPolicies: 'binary' as const, run: gcloud, sleep: sleepSeconds, log }

  async function confirmStartup() {
    const runner = await readFleet()
    const installed = installedRunnerSelector(runner)
    for (const batch of runner.batches) {
      const { urn, revision } = assignment(runner.policies, batch)
      if (!beforeStartup.has(urn) || beforeStartup.get(urn) === revision) {
        throw new PulumiDeployError(`Expected a new OS Config revision for ${batch.name} after boot publication`)
      }
      waitForCompliance({
        ...compliance, targets: batch.hosts.map(host => host.name), zone: batch.zone,
        assignment: batch.name, identity: installed.version, revision,
      })
    }
  }

  function releaseSnapshot(fleet: RunnerFleet) {
    const installed = installedRunnerSelector(fleet)
    if (installed.kind !== 'release') throw new PulumiDeployError('API promotion requires a released Runner')
    const release = releaseRunner(installed.version, pins)
    return fleet.batches.map(batch => ({
      assignment: batch.name, zone: batch.zone, revision: assignment(fleet.policies, batch).revision,
      identity: installed.version, release, hosts: batch.hosts,
    }))
  }

  type Snapshot = ReturnType<typeof releaseSnapshot>
  let accepted: Snapshot | undefined

  const checkReleaseFleet = (fleet: RunnerFleet, expected?: Snapshot) => {
    const snapshot = releaseSnapshot(fleet)
    if (expected && !isDeepStrictEqual(snapshot, expected))
      throw new PulumiDeployError('Runner fleet or policy revision changed since preflight')
    verifyLiveRunnerInventory(fleet, project, scope.region, gcloud)
    verifyRunnerPolicyRevisions(fleet, livePolicyRevision)
    const requests = snapshot.map(({ hosts, ...batch }) => ({
      ...compliance, ...batch, targets: hosts.map(host => host.name), labels: hosts.map(host => host.labels),
    }))
    return { snapshot, requests }
  }

  // A canary may drift while later batches converge. Re-read all reports at the
  // end of the wait and again inside the scoped API program before it registers resources.
  async function confirmRelease() {
    const { snapshot, requests } = checkReleaseFleet(await readFleet())
    for (const request of requests) waitForCompliance(request)
    verifyReleaseReports(checkReleaseFleet(await readFleet(), snapshot).requests)
    accepted = snapshot
  }

  let step: Step = { phase: 'full' }
  let precedingUpdate: string | undefined
  async function checkPrecedingUpdate() {
    if (!precedingUpdate) return
    const last = await stack.info(false)
    if (last?.message !== precedingUpdate || last.result !== 'succeeded') {
      throw new Error('Another stack update intervened during the Runner rollout; retry the deployment')
    }
  }

  function validateDeploymentStep(resources: DeployedResource[], phase: RunnerPhase) {
    const retirement = !manual && (step.phase === 'confirm-startup' || step.phase === 'retire-grant')
    const plan = planDeployment(resources)
    const { preserveStartup } = plan
    const { steps, legacy, runner } = retirement
      ? retirementPlan(readRunnerState({ app, stage, environment, resources }), preserveStartup) : plan
    const current = steps.find(s => s.phase === step.phase && s.batch === step.batch)
    if (!current || JSON.stringify(current.targets) !== JSON.stringify(step.targets)) {
      throw new Error('Scoped targets changed before execution; review the stage with --components api+runner')
    }
    if (step.phase === 'confirm') {
      const published = rolloutRevisions.get(step.batch)
      if (assignment(resources, step.batch).revision !== published || livePolicyRevision(step.batch.name, step.batch.zone) !== published) {
        throw new PulumiDeployError(`Runner policy changed before startup confirmation for ${step.batch.name}; retry the rollout`)
      }
    } else if (manual && step.batch) {
      const pending = precedingUpdate ? [step.batch] : manual.batches
      for (const batch of pending) {
        if (assignment(resources, batch).revision !== batch.revision) {
          throw new PulumiDeployError(`Preflight revision differs from the checkpoint for ${batch.name}; refresh the stage and retry`)
        }
      }
    }

    if (legacy.length && (phase === 'full' || phase === 'boot')) {
      if (intent === 'deploy') throw new Error('Runner startup field still needs adoption; retry the deployment')
      const eligible = legacy.filter(urn => !preserveStartup?.has(urn))
      if (eligible.length) log(`After adoption, publish the candidate startup script to: ${eligible.join(', ')}`)
    }
    const boot = (phase === 'boot' || phase === 'confirm-startup' || phase === 'retire-grant') && intent === 'deploy'
    let installedRunner
    if (boot || components === 'api') {
      const fleet = runner ?? readRunnerState({ app, stage, resources, environment })
      if (boot) verifyRunnerPolicyRevisions(fleet, livePolicyRevision)
      if (components === 'api' && accepted) verifyReleaseReports(checkReleaseFleet(fleet, accepted).requests)
      if (!manual && phase === 'boot') afterBoot = retirementPlan(fleet, preserveStartup).steps
      if (phase === 'confirm-startup') {
        for (const batch of fleet.batches) {
          const { urn, revision } = assignment(fleet.policies, batch)
          beforeStartup.set(urn, revision)
        }
      }
      installedRunner = installedRunnerSelector(fleet)
    }
    if (!manual) return { installedRunner, preserveStartup }
    if (!runner) throw new PulumiDeployError('Manual updates require the Runner component')
    // Check every host before the first policy write, then read again under the boot update's lock.
    const manualBoot = {
      needsAgentGrant: manual.batches.some(usesStagedAgent),
      scripts: new Map(runner.instances.map(vm => [vm.urn, manualRunnerBoot(vm, manual.binary)])),
    }
    const manualPolicy = step.phase === 'policy' && step.batch?.rolloutPolicies
      ? { resourceName: step.batch.resourceName, osPolicies: step.batch.rolloutPolicies } : step.batch
    return { installedRunner, manualBoot, manualPolicy }
  }

  const publishing = intent === 'deploy' || intent === 'diff'
  const stack: PulumiStack = await createStackWith({
    projectName: app,
    stackName: stage,
    program: async () => {
      if (!publishing) return programWith({ ...programInput, phase: 'adopt' })()
      await checkPrecedingUpdate()
      const resources = await readResources()
      const phase = step.phase === 'confirm' ? 'policy' : step.phase
      const validated = validateDeploymentStep(resources, phase)
      return programWith({
        ...programInput, ...validated, manualBinary: manual?.binary, phase, preview: intent === 'diff',
        readResources: async () => resources,
      })()
    },
    envVars: environment,
    backendUrl: `gs://${state.bucket}`,
    ...(components === 'api+runner' ? {} : { selectOnly: true }),
  })

  // Scoped requests must establish their target workload before writing stack configuration.
  const plan = publishing ? planDeployment((await stack.exportStack()).deployment?.resources ?? []).steps : [step]
  if (independentRunner && components === 'api') await confirmRelease()

  // Release planning skips runner:build. Verify the deploying checkout's pins before any policy changes.
  if (intent === 'deploy' && components !== 'api' && !manual) {
    stageAgents({ app, stage, project, run: gcloud, log })
  }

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
  async function executeDeploymentPlan(plan: Step[]) {
    const message = plan.length > 1 && intent === 'deploy' ? `mdeploy Runner rollout ${randomUUID()}` : undefined
    for (const planned of plan) {
      step = planned
      if (step.targets) log(`pulumi ${step.phase} targets: ${step.targets.join(', ')}`)
      const phaseMessage = message && `${message} (${[step.phase, step.batch?.resourceName].filter(Boolean).join(' ')})`
      await ACT[intent](stack, { onOutput, ...(phaseMessage ? { message: phaseMessage } : {}),
        ...(step.targets ? { target: step.targets, targetDependents: false } : {}) })
      precedingUpdate = phaseMessage
      if (step.phase === 'boot') plan.push(...afterBoot)
      if (step.phase === 'confirm-startup') await confirmStartup()
      if (step.batch) {
        const published = assignment(await readResources(), step.batch)
        if (step.batch.rolloutPolicies) {
          if (published.revision === step.batch.revision || published.revision === rolloutRevisions.get(step.batch)) {
            throw new PulumiDeployError(`Expected a new OS Config revision for ${step.batch.name} during ${step.phase}`)
          }
          if (step.phase === 'policy') rolloutRevisions.set(step.batch, published.revision)
        }
        step.batch.waitForCompliance(published.revision)
      }
    }
    if (step.phase === 'confirm') await checkPrecedingUpdate()
  }

  try {
    await executeDeploymentPlan(plan)
    if (independentRunner && components === 'api+runner') await confirmRelease()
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
  stageAgents?: PulumiDeployInput['stageAgents']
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
  stageAgents,
  createStackWith,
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
      ...(stageAgents ? { stageAgents } : {}),
      ...(createStackWith ? { createStackWith } : {}),
    })
  },
})
