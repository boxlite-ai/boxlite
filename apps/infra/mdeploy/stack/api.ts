/*
 * The control plane: the one workload that answers a request from outside.
 *
 * What it may do is described as capabilities rather than as policy. *Vend a
 * credential for one box's volume* is one sentence on both clouds; what it
 * expands into is not. On AWS it becomes an `sts:AssumeRole` on a named role
 * whose trust policy names this task role, plus the bucket-lifecycle actions
 * the API demonstrably calls and no others — deliberately not `s3:*`, because
 * that tail is what would let a compromised control plane make a customer's
 * volume public. On GCP the same capability is a `serviceAccountTokenCreator`
 * binding and two storage roles.
 *
 * Writing them as capabilities is what keeps the expansion in one file per
 * cloud. The alternative — a policy document in the shared module — would name
 * an ARN, which is the point at which a module stops being portable.
 *
 * `secrets` is separate from `environment` and is not a convenience. A value in
 * `environment` reaches the container as plain text that anyone who can
 * describe the task definition or the revision can read, and every revision
 * ever registered keeps its own copy. A name in `secrets` is an *address* the
 * platform resolves just before the container starts, so the value never enters
 * the deploy, the task definition, or the revision at all.
 */

import type { Cache } from './cache.ts'
import type { ClickHouse } from './clickhouse.ts'
import type { Database } from './database.ts'
import type { Placement } from './network.ts'
import type { RegistryCredentialStore } from './registry-credentials.ts'
import type { CheckpointArchives, Storage } from './storage.ts'
import type { WorkloadHost } from './cluster.ts'

/**
 * What the API is allowed to do, said once and expanded per cloud.
 *
 * A closed union rather than free-form strings: a capability nobody expanded
 * should be a type error in the provider bundle, not a permission that silently
 * did nothing until the first request that needed it.
 */
export type ApiCapability =
  | { kind: 'list-own-bucket'; storage: Storage }
  | { kind: 'manage-app-source'; storage: Storage }
  | { kind: 'manage-volume-buckets'; storage: Storage }
  | { kind: 'vend-volume-credentials'; storage: Storage }
  // Delete checkpoint archives; the runners write and read them.
  | { kind: 'manage-checkpoint-archives'; checkpoints: Extract<CheckpointArchives, { active: true }> }
  | { kind: 'read-telemetry'; clickhouse: ClickHouse }
  | { kind: 'read-secret'; ref: $util.Output<string> }
  | { kind: 'write-registry-credentials'; store: Extract<RegistryCredentialStore, { active: true }> }
  /**
   * Grow the stage's runner data disks online, which only GCP answers: the
   * runner names the disks its environment carried, and what is carried is
   * derived in the runner provider from the stack's own naming. Every other
   * cloud keeps no per-host data disk and is handed none of this.
   */
  | { kind: 'resize-runner-disks' }
  | { kind: 'read-filestore-instances'; projects: readonly string[] }

/*
 * The two public names, from the one module that composes them.
 *
 * Re-exported rather than defined here because `bootstrap/` needs the same
 * answer — Auth0's callback URL is the dashboard's host — and it is type-checked
 * by a program that has none of this file's engine globals. `hosts.ts` carries
 * no cloud and no engine, so every caller can reach the one rule.
 */
export { publicHostsFor, type PublicHosts } from './hosts.ts'

export type ApiRequest = {
  minInstances?: number
  maxInstances?: number
  instance?: { cpu: number; memoryMiB: number }
  image: $util.Input<string>
  port: number
  /** The stage's own domain. `publicHostsFor` turns it into the two names served. */
  domain: string
  /** Values the container reads, already assembled. */
  environment: Record<string, $util.Input<string>>
  /** Names it reads by reference. See the note above. */
  secrets: Record<string, $util.Input<string>>
  capabilities: ApiCapability[]
}

/** What the API needs to exist before it can be placed. */
export type ApiDependencies = {
  host: WorkloadHost
  placement: Placement
  database: Database
  cache: Cache
  storage: Storage
  /**
   * The telemetry store it reads back, or the disabled handle.
   *
   * Here as well as in `capabilities` because the two say different things: a
   * capability is what the API is *allowed* to do, and this is what it is
   * *handed*. The reader password reaches the container by reference, and the
   * grant to resolve that reference is the capability — a stage with either and
   * not the other has an API that either cannot read its own telemetry or holds
   * a permission it never uses.
   */
  clickhouse: ClickHouse
  /** Everything that has to be reconciled before a task is placed. */
  waitFor: any[]
}

export type Api = {
  /** The origin the dashboard is served from, with no trailing slash. */
  url: $util.Output<string>
  /** Where the proxy and the runner reach it, which is not always the same. */
  address: $util.Output<string>
  /**
   * The identity the API runs as, which the storage module's credential
   * vending has to name in a trust policy. An Output because it does not exist
   * until the service does — and the role it names cannot be created before
   * this, which is why the composition root declares that role's *name* up
   * front and its resource afterwards.
   */
  identity: $util.Output<string>
  /**
   * What this cloud's monitoring knows the API by.
   *
   * Cloud-neutral by name and not by value: on AWS it is the load balancer's
   * ARN suffix, which is how CloudWatch dimensions a metric; on GCP it is the
   * Cloud Run service's name, which is how a log-based metric filters one. The
   * alarms module carries it through without reading it, so neither cloud's
   * spelling reaches a shared file — and neither has to derive it from a URL,
   * which is where it would silently stop matching.
   */
  metricTarget: $util.Output<string>
  ready: any[]
}

export type ApiProvider = (request: ApiRequest) => Api

/** The port the container listens on. The same on both clouds. */
export const API_PORT = 3000

export class ApiCapacityError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'ApiCapacityError'
  }
}

/**
 * MiB reserved for the primary process, and the footprint one worker may not
 * go under. Mirrors the runtime gate constants in
 * `apps/api/src/cluster/cluster-config.ts` (`PRIMARY_RESERVED_MIB`,
 * `PER_WORKER_MINIMUM_MIB`, `MEMORY_SAFETY_FACTOR`) — the two must change
 * together: the runtime gate clamps, this one refuses the deploy.
 */
const PRIMARY_RESERVED_MIB = 128
const PER_WORKER_MINIMUM_MIB = 1152
/** The share of the instance's memory the API budgets itself for. */
const MEMORY_SAFETY_FACTOR = 0.9

/**
 * The instance must be able to hold one cluster worker per configured CPU.
 *
 * The API forks as many workers as its container has vCPUs, and each worker
 * needs a floor of memory to live in; a stage that halves the memory of a
 * multi-core instance would not fail at deploy time — it would start, read
 * its cgroup, clamp itself to one worker, and quietly keep paying for cores
 * it never uses. Running the runtime's own memory gate here makes the CPU
 * count the single input: a stage wanting the old single-process behavior
 * says so with `API_CLUSTER_WORKERS=0` (or `1`), and the check steps aside.
 */
export const assertApiClusterCapacity = ({
  instance,
  environment,
}: {
  instance?: { cpu: number; memoryMiB: number }
  environment: Record<string, unknown>
}): void => {
  if (!instance || instance.cpu < 2) return
  const override =
    typeof environment.API_CLUSTER_WORKERS === 'string' ? environment.API_CLUSTER_WORKERS.trim() : undefined
  if (override === '0' || override === '1') return
  const allowed = Math.floor(
    (MEMORY_SAFETY_FACTOR * instance.memoryMiB - PRIMARY_RESERVED_MIB) / PER_WORKER_MINIMUM_MIB,
  )
  if (allowed >= instance.cpu) return
  throw new ApiCapacityError(
    `api.instance ${instance.cpu} CPUs need memory for ${instance.cpu} workers: ` +
      `floor((0.9 × ${instance.memoryMiB}MiB − 128MiB) / ${PER_WORKER_MINIMUM_MIB}MiB) = ${allowed}. ` +
      'Raise instance.memoryMiB so every core can hold a worker, or set API_CLUSTER_WORKERS=0 in the api environment to keep a single process',
  )
}
