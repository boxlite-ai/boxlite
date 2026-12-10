/*
 * The control plane on ECS, behind an application load balancer and a CDN.
 *
 * Two front doors, and both are deliberate. The CDN serves the dashboard's
 * static assets at the dashboard's own host; the load balancer answers
 * `api.<domain>` directly, because CloudFront caps a WebSocket at ten minutes
 * and times an origin read out at sixty seconds — which breaks `/attach`,
 * build-log streaming and file uploads. `url` is the CDN's and `address` is the
 * load balancer's, which is why the contract has both.
 *
 * The idle timeout is raised to an hour to match. AWS's own guidance is that a
 * target's keep-alive must be at least the balancer's idle timeout, and
 * `apps/api` sets its Node `keepAliveTimeout` to agree; the pair is what stops
 * a long-idle exec attach from being closed with a 408.
 *
 * Capabilities are expanded here, and this is the only file that knows what
 * *read telemetry* or *vend a volume credential* means on AWS. Each becomes an
 * inline policy on the task role, and each action list is one the API
 * demonstrably calls — see `storage.ts` for why that matters more than it
 * usually does.
 */

import type { Api, ApiCapability, ApiDependencies, ApiProvider, ApiRequest } from '../../api.ts'
import { publicHostsFor } from '../../api.ts'
import { denyPublicInternalRoutes } from './internal-route-policy.ts'
import { CACHE_PASSWORD_VARIABLE } from '../../cache.ts'
import { CLICKHOUSE_PASSWORD_VARIABLE } from '../../clickhouse.ts'
import type { WorkloadHost } from '../../cluster.ts'
import { DATABASE_PASSWORD_VARIABLE } from '../../database.ts'
import type { Placement } from '../../network.ts'
import type { StorageBinding } from '../../storage.ts'

const HEALTH = {
  interval: '30 seconds',
  timeout: '5 seconds',
  healthyThreshold: 2,
  unhealthyThreshold: 3,
} as const

/** An hour, to match `apps/api`'s own keep-alive. See the note above. */
const IDLE_TIMEOUT_SECONDS = 3_600

const onAws = (storage: { binding: StorageBinding }): Extract<StorageBinding, { cloud: 'aws' }> => {
  if (storage.binding.cloud !== 'aws') throw new Error(`The AWS API was handed ${storage.binding.cloud} storage`)
  return storage.binding
}

/**
 * One capability, as the policy documents it becomes.
 *
 * A closed switch rather than a lookup table: a capability added to the
 * contract and not to this switch is a compile error here, which is the only
 * place it could be caught before the request that needed it.
 */
const grantsFor = (capability: ApiCapability): $util.Input<string>[] => {
  switch (capability.kind) {
    case 'list-own-bucket':
      return [onAws(capability.storage).listGrant]
    case 'manage-app-source':
      return [
        onAws(capability.storage).bucketArn.apply((arn: string) =>
          JSON.stringify({
            Version: '2012-10-17',
            Statement: [
              {
                Effect: 'Allow',
                Action: ['s3:GetObject', 's3:PutObject', 's3:DeleteObject'],
                Resource: [`${arn}/cloud-apps/*`],
              },
            ],
          }),
        ),
      ]
    case 'manage-volume-buckets':
      return [onAws(capability.storage).lifecycleGrant]
    case 'vend-volume-credentials':
      return [
        onAws(capability.storage).credentialVending.roleArn.apply((arn: string) =>
          JSON.stringify({
            Version: '2012-10-17',
            Statement: [{ Effect: 'Allow', Action: ['sts:AssumeRole'], Resource: [arn] }],
          }),
        ),
      ]
    case 'read-telemetry':
      // The password is delivered by reference, so the task role has to be
      // allowed to resolve that reference. Nothing else in Secrets Manager.
      return capability.clickhouse.active
        ? [
            capability.clickhouse.reader.passwordRef.apply((arn: string) =>
              JSON.stringify({
                Version: '2012-10-17',
                Statement: [{ Effect: 'Allow', Action: ['secretsmanager:GetSecretValue'], Resource: [arn] }],
              }),
            ),
          ]
        : []
    case 'read-secret':
      return [
        capability.ref.apply((arn: string) =>
          JSON.stringify({
            Version: '2012-10-17',
            Statement: [{ Effect: 'Allow', Action: ['secretsmanager:GetSecretValue'], Resource: [arn] }],
          }),
        ),
      ]
    case 'write-registry-credentials':
      // This cloud runs no registry proxy and so keeps no credential store,
      // and the stack only asks for this where one is active. Reaching here
      // means that changed without anyone deciding what the grant is.
      throw new Error(`AWS keeps no registry credential store, but was handed one on ${capability.store.binding.cloud}`)
    case 'manage-checkpoint-archives':
      // Checkpoint storage is reserved on this cloud, and the stack asks for
      // this only where a checkpoint bucket is active.
      throw new Error('AWS keeps no checkpoint bucket yet, but was asked to grant one')
    case 'read-filestore-instances':
      throw new Error('AWS has no GCP Filestore instances to read')
    case 'resize-runner-disks':
      // This cloud's runners keep box state on the root disk; there is no
      // per-host data disk to grow. Reaching here means the stack was composed
      // for a capability whose cloud has nothing to bound it to.
      throw new Error('AWS keeps no per-runner data disk, so there is nothing to resize')
  }
}

export const awsApiProvider =
  ({
    dependencies,
    dns,
    domain,
    dashboardDomain,
  }: {
    dependencies: ApiDependencies
    dns: ReturnType<typeof sst.cloudflare.dns>
    /** The stage's own domain. `api.<domain>` is what the balancer answers on. */
    domain: string
    /** Where the dashboard is served, or null for the stage domain itself. */
    dashboardDomain: string | null
  }): ApiProvider =>
  (request: ApiRequest): Api => {
    const host = dependencies.host as Extract<WorkloadHost, { cloud: 'aws' }>
    const placement = dependencies.placement as Extract<Placement, { cloud: 'aws' }>
    const storage = onAws(dependencies.storage)
    /*
     * The CDN's name and the balancer's, from the one function that composes
     * them. `api-environment.ts` asks the same one for the two origins it hands
     * the dashboard, so neither front door can be published on a name the
     * dashboard was not told about.
     */
    const hosts = publicHostsFor({ domain, dashboardDomain })

    const service = new sst.aws.Service(
      'Api',
      {
        cluster: host.cluster,
        wait: true,
        image: request.image,
        loadBalancer: {
          domain: { name: hosts.api, dns },
          rules: [{ listen: '443/https', forward: `${request.port}/http` }],
          // The API is mounted globally under /api, so the balancer's default
          // probe of `/` would mark every healthy task unhealthy.
          health: { [`${request.port}/http`]: { path: '/api/health', ...HEALTH } },
        },
        environment: request.environment,
        // Every name that reaches the container by reference: the store's own
        // addresses, and the three passwords the stack decided.
        ssm: {
          ...request.secrets,
          [DATABASE_PASSWORD_VARIABLE]: dependencies.database.binding.passwordRef,
          [CACHE_PASSWORD_VARIABLE]: dependencies.cache.binding.passwordRef,
          ...(dependencies.clickhouse.active
            ? { [CLICKHOUSE_PASSWORD_VARIABLE]: dependencies.clickhouse.reader.passwordRef }
            : {}),
        },
        transform: {
          loadBalancer: (args: any) => {
            args.loadBalancerType = 'application'
            args.idleTimeout = IDLE_TIMEOUT_SECONDS
          },
          // The reachability the network arranged, plus membership of the two
          // data stores' own groups. Attached rather than assumed: a task
          // without them cannot reach the database however correct its
          // credentials are.
          service: (args: any) => {
            args.networkConfiguration = {
              ...args.networkConfiguration,
              subnets: placement.subnets,
              securityGroups: [
                ...placement.securityGroups,
                dependencies.database.binding.clientGrant,
                dependencies.cache.binding.clientGrant,
              ],
              assignPublicIp: false,
            }
          },
        },
      },
      { dependsOn: dependencies.waitFor },
    )

    const worker = new sst.aws.Service(
      'CloudAppWorker',
      {
        cluster: host.cluster,
        wait: true,
        image: request.image,
        // Same inheritance concern as the GCP worker: the stage's DB_POOL_MIN
        // and aggressive warmup are meant for the API, and the worker polls
        // lazily, so it must not hold connections against the same database.
        // API_CLUSTER_WORKERS=0 keeps it a single process: the worker is one
        // instance by design (scaling: min 1, max 1), and its CPU would
        // otherwise fork workers it has no use for.
        environment: {
          ...request.environment,
          CLOUD_APP_PROCESS_ROLE: 'worker',
          RUN_MIGRATIONS: 'false',
          DB_POOL_MIN: '0',
          DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false',
          API_CLUSTER_WORKERS: '0',
        },
        ssm: {
          ...request.secrets,
          [DATABASE_PASSWORD_VARIABLE]: dependencies.database.binding.passwordRef,
          [CACHE_PASSWORD_VARIABLE]: dependencies.cache.binding.passwordRef,
          ...(dependencies.clickhouse.active
            ? { [CLICKHOUSE_PASSWORD_VARIABLE]: dependencies.clickhouse.reader.passwordRef }
            : {}),
        },
        scaling: { min: 1, max: 1 },
        transform: {
          service: (args: any) => {
            args.networkConfiguration = {
              ...args.networkConfiguration,
              subnets: placement.subnets,
              securityGroups: [
                ...placement.securityGroups,
                dependencies.database.binding.clientGrant,
                dependencies.cache.binding.clientGrant,
              ],
              assignPublicIp: false,
            }
          },
        },
      },
      { dependsOn: [service, ...dependencies.waitFor] },
    )

    /*
     * The role the API assumes to vend a per-organization credential.
     *
     * Created here rather than in the storage module because its trust policy
     * has to name the task role, which exists only once the service does. The
     * storage module declared its *name* up front, which is what breaks the
     * cycle: the API's environment could carry the name before the role was
     * real.
     */
    denyPublicInternalRoutes(service.nodes.loadBalancer.arn)
    const vending = new aws.iam.Role('S3AccessRole', {
      name: storage.credentialVending.roleName,
      assumeRolePolicy: $util
        .all([service.nodes.taskRole.arn, worker.nodes.taskRole.arn])
        .apply(([taskRoleArn, workerRoleArn]: string[]) =>
          JSON.stringify({
            Version: '2012-10-17',
            Statement: [
              { Effect: 'Allow', Principal: { AWS: [taskRoleArn, workerRoleArn] }, Action: 'sts:AssumeRole' },
            ],
          }),
        ),
    })
    // What a vended session may do at most. The per-organization session policy
    // the API attaches narrows it further; effective access is the intersection.
    new aws.iam.RolePolicy('S3AccessRolePolicy', {
      role: vending.name,
      policy: storage.bucketArn.apply((bucketArn: string) =>
        JSON.stringify({
          Version: '2012-10-17',
          Statement: [
            { Effect: 'Allow', Action: ['s3:GetObject', 's3:PutObject'], Resource: [`${bucketArn}/*`] },
            { Effect: 'Allow', Action: ['s3:ListBucket'], Resource: [bucketArn] },
          ],
        }),
      ),
    })

    const attached = request.capabilities.flatMap(grantsFor).map(
      (policy, index) =>
        new aws.iam.RolePolicy(`ApiCapability${index}`, {
          role: service.nodes.taskRole.name,
          policy,
        }),
    )
    const workerGrants = request.capabilities
      .flatMap(grantsFor)
      .map(
        (policy, index) =>
          new aws.iam.RolePolicy(`CloudAppWorkerCapability${index}`, { role: worker.nodes.taskRole.name, policy }),
      )

    /*
     * The CDN, which serves the dashboard's static assets on its own host.
     *
     * SST's Router creates its placeholder origin as `http-only`, and that wins
     * over the per-request override its CloudFront function sets for HTTPS
     * origins — CloudFront then refuses the TLS handshake and answers 502.
     * Flipping it to `https-only` is what makes the function's override take.
     */
    const cdn = new sst.aws.Router('ApiCdn', {
      domain: { name: hosts.dashboard, dns },
      transform: {
        cdn: (args: any) => {
          args.origins = $util.output(args.origins).apply((origins: any[]) =>
            (origins ?? []).map((origin: any) => ({
              ...origin,
              customOriginConfig: origin.customOriginConfig
                ? { ...origin.customOriginConfig, originProtocolPolicy: 'https-only', originReadTimeout: 60 }
                : origin.customOriginConfig,
            })),
          )
        },
      },
    })
    cdn.route('/', service.url)

    return {
      url: cdn.url.apply((url: string) => url.replace(/\/$/, '')),
      address: service.url.apply((url: string) => url.replace(/\/$/, '')),
      identity: service.nodes.taskRole.arn,
      // CloudWatch dimensions a load balancer by the tail of its ARN, from
      // `app/` onward. Taken from the resource rather than parsed out of a URL,
      // which is where it would quietly stop matching.
      metricTarget: service.nodes.loadBalancer.arnSuffix,
      ready: [service, worker, ...attached, ...workerGrants],
    }
  }
