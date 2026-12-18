/*
 * The GCP stack, run by Pulumi rather than by SST.
 *
 * The modules under `mdeploy/stack/` name no cloud and no engine — they are
 * written against `StackProviders` and against a handful of names SST happens
 * to inject as globals. The GCP provider bundle uses no SST component at all:
 * every resource in it is a plain provider resource — `gcp.*`, plus `random.*`
 * for the two generated passwords and `cloudflare.*` for the DNS records — and
 * `$util` is `@pulumi/pulumi` under another name. So the only thing standing
 * between that bundle and a plain Pulumi program is who defines those names.
 *
 * This file defines them, and then runs the same `deployStack` the SST path
 * runs. Not one line of the stack changes, which is the point: two engines, one
 * description of BoxLite. The AWS path keeps SST because its providers do use
 * SST components — `sst.aws.Vpc`, `sst.aws.Cluster`, `sst.aws.Service` — and
 * nothing else can instantiate those.
 *
 * What this buys is the state backend. SST keeps state only in S3, R2 or a
 * directory on the machine, and its `Home` interface is unimplementable outside
 * its own package. Pulumi's own backend takes `gs://`, so a GCP stage can keep
 * its state in the project it deploys into and needs no other cloud's
 * credentials to deploy at all.
 */

import type { Components } from '../src/components.ts'
import { readStackEnvironment } from '../src/stack-env.ts'
import { PROXY_KEYS } from '../src/env.ts'
import { selectBuilds, verifyApplyVersion } from '../src/apply-builds.ts'
import { gcpRunnerArtifactsBucket, resolveRunnerBinary } from '../stack/runner-binary.ts'
import type { deployStack } from '../stack/index.ts'

export class PulumiProgramError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'PulumiProgramError'
  }
}

/**
 * The Pulumi modules the stack needs, in the shape they already have.
 *
 * Structural rather than imported, for the same reason mstage describes the
 * Google clients structurally: a test should be able to drive the wiring
 * without the packages, and mdeploy floats to repositories that have not
 * adopted GCP.
 *
 * Six, not one. `gcp` is the obvious one; the rest are what the GCP bundle also
 * reaches for, and each was found by reading it rather than by assuming.
 * `random` generates the database and cache passwords and each extra runner's
 * token, `cloudflare` writes the two DNS records — the zone is not Google's on
 * either cloud — `kubernetes` places the proxy in GKE, and `command` runs the
 * post-deploy registration of the runners the API does not seed itself.
 *
 * `command` is the one SST supplies on its own, which is why the AWS providers
 * use it with nothing declared: this engine has no such bundle and injects only
 * what is listed here. A missing one is not a type error anywhere — the deploy
 * reaches that module and dies on `command is not defined`, halfway through an
 * apply.
 */
export type PulumiModules = {
  pulumi: {
    runtime?: { isDryRun(): boolean }
    interpolate: unknown
    output: unknown
    jsonStringify: unknown
    all: unknown
    secret: unknown
  }
  gcp: object
  random: object
  cloudflare: object
  command: object
  kubernetes: object
}

/** What a program returns to the engine: the stack's outputs, by name. */
export type ProgramOutputs = Record<string, unknown>

export type ModuleLoader = () => Promise<PulumiModules>

const PULUMI = '@pulumi/pulumi'
const PULUMI_GCP = '@pulumi/gcp'
const PULUMI_RANDOM = '@pulumi/random'
const PULUMI_CLOUDFLARE = '@pulumi/cloudflare'
const PULUMI_COMMAND = '@pulumi/command'
const PULUMI_KUBERNETES = '@pulumi/kubernetes'

/**
 * The real modules, imported only when a GCP stage asks for them.
 *
 * The specifiers are constants rather than literals on purpose. A literal would
 * make typechecking this file require every provider package to be installed, and
 * `@pulumi/gcp` is a large download that no AWS stage needs. Resolving them at
 * runtime, when a GCP stage is actually deploying, does not.
 */
const loadModules: ModuleLoader = async () => {
  try {
    const [pulumi, gcp, random, cloudflare, command, kubernetes] = await Promise.all([
      import(PULUMI),
      import(PULUMI_GCP),
      import(PULUMI_RANDOM),
      import(PULUMI_CLOUDFLARE),
      import(PULUMI_COMMAND),
      import(PULUMI_KUBERNETES),
    ])
    return { pulumi: pulumi as PulumiModules['pulumi'], gcp, random, cloudflare, command, kubernetes }
  } catch (error) {
    throw new PulumiProgramError(
      `A GCP stage needs ${[
        PULUMI,
        PULUMI_GCP,
        PULUMI_RANDOM,
        PULUMI_CLOUDFLARE,
        PULUMI_COMMAND,
        PULUMI_KUBERNETES,
      ].join(', ')} ` +
        `installed in apps/infra. Install them, or pass a loader to gcpProgram. (${(error as Error).message})`,
    )
  }
}

/**
 * Gives the stack the names SST would have injected.
 *
 * Globals rather than imports because that is what the stack already reads, and
 * rewriting every reference across a dozen modules to reach the same objects by
 * another name would be a change to the AWS path as well — a refactor with no
 * behaviour in it, on the one file set that deploys today.
 *
 * `$transform` and `sst` are deliberately left undefined. Their only callers
 * are the AWS role-boundary rule and the AWS providers' components, both of
 * which belong to the AWS engine; a GCP resource that reached for either should
 * fail loudly here rather than silently do nothing.
 */
export const installGlobals = ({
  modules,
  app,
  stage,
  target = globalThis as Record<string, unknown>,
}: {
  modules: PulumiModules
  app: string
  stage: string
  target?: Record<string, unknown>
}): void => {
  target.$app = { name: app, stage }
  target.$util = modules.pulumi
  target.$interpolate = modules.pulumi.interpolate
  target.$output = modules.pulumi.output
  target.$jsonStringify = modules.pulumi.jsonStringify
  target.$resolve = modules.pulumi.all
  target.gcp = modules.gcp
  target.random = modules.random
  target.cloudflare = modules.cloudflare
  target.command = modules.command
  target.kubernetes = modules.kubernetes
}

export type ProgramInput = {
  applying?: boolean
  components: Components
  /** The app and stage this deploy is for. Both name the state it adopts. */
  app: string
  stage: string
  /** Where the stage lives. `mstage.config.json` declares it; nothing repeats it. */
  region: string
  /** The project this stage deploys into, which mstage also pins its store to. */
  project: string
  /**
   * The zone this stage's machines are created in, or null for the region's
   * first. Declared per stage in `mstage.config.json`, beside the region.
   */
  zone?: string | null
  readResources?: () => Promise<import('../src/components.ts').DeployedResource[]>
  /**
   * The stage's configuration, handed in rather than read from `process.env`.
   * An inline Pulumi program runs inside the driver's own process, so reading
   * the ambient environment would read whatever that shell happened to hold —
   * the store is the one place a stage's configuration comes from.
   */
  environment: NodeJS.ProcessEnv
  /** Where `mdeploy.config.json` is found. Defaults to the process's own directory. */
  cwd?: string
  loadModules?: ModuleLoader
  /**
   * The stack, injected for the same reason `loadModules` is: what this
   * function decides — the order the globals are installed in, which
   * declaration the environment is read against, and the inputs handed over —
   * is provable without building a network. The default is the real one,
   * imported below after the globals exist.
   */
  deployStackWith?: typeof deployStack
}

/**
 * One deploy, as the function Pulumi calls.
 *
 * The order mirrors `sst.config.ts`'s `run()` exactly, because it is the same
 * deploy: read what this run decides, choose the provider bundle, hand it to
 * the stack.
 */
export const gcpProgram =
  ({
    app,
    stage,
    region,
    project,
    zone = null,
    applying = false,
    readResources = async () => [],
    components,
    environment,
    cwd,
    loadModules: load = loadModules,
    deployStackWith,
  }: ProgramInput) =>
  async (): Promise<ProgramOutputs> => {
    const modules = await load()
    installGlobals({ modules, app, stage })

    /*
     * Imported after the globals exist, not before. Nothing in these modules
     * reads a global while it is being evaluated today, and a static import
     * would work — but the ordering is load-bearing enough that saying it in
     * the code is cheaper than a comment asking the next person to preserve it.
     */
    const { loadDeployConfig } = await import('../src/config.ts')
    const { loadConfig: loadStageConfig } = await import('mstage/config')
    const { deployStack: realDeployStack } = await import('../stack/index.ts')
    const deployStack = deployStackWith ?? realDeployStack
    const { gcpStackProviders, zoneIn } = await import('../stack/providers/gcp/index.ts')

    const config = loadDeployConfig({ cwd, stage })
    const stageConfig = loadStageConfig({ cwd })
    const stackEnvironment = readStackEnvironment({
      environment,
      // The one declaration of which keys are the service's, not the deploy's.
      declaration: {
        groups: stageConfig.envSelectGroup,
        optional: stageConfig.envOptional,
        where: stageConfig.path,
      },
      app,
      stage,
      region,
      home: 'gcp',
    })

    /*
     * Where a build-mode binary is staged, named once for the two things that
     * need the same answer: the address resolved just below, and the read-only
     * grant the runner hosts get. The rule lives beside the resolver because
     * `runner:build` uploads to it.
     */
    const artifactsBucket = gcpRunnerArtifactsBucket({ app, stage, project })

    /*
     * Which runner binary this deploy installs, from the checkout.
     *
     * The same function `sst.config.ts` calls, so one commit resolves to one
     * binary on both clouds — a release over public HTTPS, or the object this
     * stage staged for one commit, which is `gs://` here and `s3://` there.
     */
    const { legacyFleetZoneFromState, runnerZonesFromState } = await import('../stack/providers/gcp/runner-zones.ts')
    const { hasRecordedBootGuard, verifyRunnerBoot } = await import('../src/gcp-runner-boot.ts')
    const recorded = components !== 'api' || applying ? await readResources() : []
    const retainBootGuard = hasRecordedBootGuard(recorded)
    const guarded = Boolean(stackEnvironment.apiSecrets[PROXY_KEYS] || retainBootGuard)
    const proxyApplyRun = guarded && components !== 'api' ? environment.BOXLITE_APPLY_RUN : undefined
    const checkBoot = applying && guarded && modules.pulumi.runtime?.isDryRun() === false
    const selected = applying && (guarded || environment.BOXLITE_APPLY_BUILDS)
      ? await selectBuilds({ app, stage, region, project, components, tag: stackEnvironment.tag, configRoot: config.root, environment, existing: recorded })
      : undefined
    const runnerBinary = selected?.runnerBinary ?? resolveRunnerBinary({
      environment,
      configRoot: config.root,
      staging: { cloud: 'gcp', bucket: artifactsBucket },
    })
    const resources = components === 'api' && !checkBoot ? undefined : recorded
    const runnerZones = resources && runnerZonesFromState({
      app, stage, region, fleet: stackEnvironment.runnerFleet,
      defaultZone: config.runners.runnerZone ?? zoneIn(region, zone),
      resources,
    })
    if (applying) await verifyApplyVersion(stageConfig, stage, environment)
    if (checkBoot && resources && runnerZones) {
      let rollback = false
      if (environment.BOXLITE_APPLY_BUILDS) {
        if (!/^[1-9]\d*\.[1-9]\d*$/.test(environment.BOXLITE_APPLY_RUN ?? '')) throw new Error('Missing deployment run identity')
        if (components !== 'api+runner' && !retainBootGuard) throw new Error('First proxy deployment requires api+runner')
        const { databaseCheck, recordedWriters, runDatabaseCommand } = await import('../src/gcp-proxy-database.ts')
        const command = databaseCheck(environment.BOXLITE_APPLY_PROTOCOL, components, Boolean(stackEnvironment.apiSecrets[PROXY_KEYS]))
        const { verifyPreviousRollout } = await import('../src/gcp-runner-preflight.ts')
        rollback = command === '--check-proxy-rollback'
        verifyPreviousRollout({ app, stage, project, resources, fleet: stackEnvironment.runnerFleet, components, selected: runnerBinary, rollback })
        if (retainBootGuard) {
          const writers = recordedWriters(resources, { app, stage, project, region })
          if (components !== 'runner' && !rollback) {
            const pin = selected?.builds.images.api
            if (!pin) throw new Error('Missing pinned API image for proxy verification')
            writers.checkImage = pin
          }
          await runDatabaseCommand(writers, command,
            components === 'runner' ? stackEnvironment.apiSecrets[PROXY_KEYS] : undefined)
          await verifyApplyVersion(stageConfig, stage, environment)
        }
      }
      await verifyRunnerBoot({
        app, stage, project, resources, zones: runnerZones, fleet: stackEnvironment.runnerFleet,
        update: components === 'api+runner', proxyApplyRun, rollback,
      })
    }
    const outputs = deployStack({
      providers: gcpStackProviders({
        // A Runner-only update targets OS policies and their grant. Those resources consume the Runner archive.
        apiOnly: components === 'api',
        rotationRing: retainBootGuard && components !== 'runner' && environment.BOXLITE_APPLY_RUN
          ? stackEnvironment.apiSecrets[PROXY_KEYS] : undefined,
        releaseImageManifest: components === 'runner' ? undefined : environment.BOXLITE_RELEASE_DIGESTS,
        stage,
        region,
        project,
        // The declaration, not `app` shortened here: a service account id takes
        // 30 characters and `mstage.env.json` is where that abbreviation lives.
        appShort: stageConfig.appShort,
        runnerZones,
        legacyFleetZone: resources && legacyFleetZoneFromState(app, stage, resources),
        zone,
        domain: stackEnvironment.domain,
        dashboardDomain: stackEnvironment.dashboardDomain,
        zoneId: stackEnvironment.dnsZoneId,
        relayHost: stackEnvironment.mailRelayHost,
        artifactsBucket,
        // The hosts are bounded by the same prefix the storage module bounds
        // the API with, so it is read from the one declaration of it.
        volumePrefix: config.storage.volumePrefix,
        managedClickHouse: stackEnvironment.managedClickHouse,
        secretServer: {
          channel: environment.SECRET_SERVER_INCIDENT_CHANNEL,
          fetchLimit: environment.SECRET_SERVER_FETCH_LIMIT,
        },
        otelOpenapiEnabled: stackEnvironment.otelOpenapiEnabled,
        clickStackConsumer: stackEnvironment.clickStackConsumer,
      }),
      config,
      inputs: {
        clickHouseRetentionHours: stackEnvironment.clickHouseRetentionHours,
        stage,
        tag: stackEnvironment.tag,
        pinnedApiImage: selected?.pinnedApiImage,
        retainBootGuard,
        proxyApplyRun,
        domain: stackEnvironment.domain,
        proxyDomain: stackEnvironment.proxyDomain,
        proxyProtocol: stackEnvironment.proxyProtocol,
        proxyTemplateUrl: stackEnvironment.proxyTemplateUrl,
        internetEgress: true,
        senderDomain: stackEnvironment.senderDomain,
        userDomain: stackEnvironment.userDomain,
        runnerBinary,
        runnerFleet: stackEnvironment.runnerFleet,
        filestoreProjects: stackEnvironment.filestoreProjects,
        apiEnvironment: stackEnvironment.apiEnvironment,
        apiSecrets: stackEnvironment.apiSecrets,
        proxyEnvironment: stackEnvironment.proxyEnvironment,
        proxySecrets: stackEnvironment.proxySecrets,
        collectorEnvironment: stackEnvironment.collectorEnvironment,
        collectorSecrets: stackEnvironment.collectorSecrets,
        runnerEnvironment: stackEnvironment.runnerEnvironment,
        runnerSecrets: stackEnvironment.runnerSecrets,
      },
    })

    return { ...outputs }
  }
