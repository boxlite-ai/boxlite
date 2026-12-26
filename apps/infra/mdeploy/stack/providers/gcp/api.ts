/*
 * The control plane as a Cloud Run service, behind two load balancers.
 *
 * A global one for the internet and a regional internal one for this network,
 * both in front of the same service and both answering `api.<domain>`. The
 * second exists because the first is the only way in that ever existed, and a
 * runner sitting one subnet away was taking it — out through Cloud NAT to an
 * anycast address and back. The note above `ApiInternalEndpointGroup` says how
 * the name comes to mean two different addresses depending on who asks.
 *
 * The load balancer is what makes the two front doors of the AWS side one door
 * here. There, a CDN serves the dashboard's assets on its own host and a second
 * balancer answers `api.<domain>`, because CloudFront caps a WebSocket at ten
 * minutes. Google's global load balancer has no such cap and its CDN is a flag
 * on the same backend, so one balancer answers both names.
 *
 * One balancer, still two names, and `publicHostsFor` is what says which two.
 * `api.<domain>` is not decoration: it is what `DASHBOARD_BASE_API_URL`
 * defaults to, what the SDKs are configured with, and what `address` means on
 * the other cloud. Serving only the dashboard's host would leave every one of
 * those pointed at a hostname nothing answers — a stack that deploys green and
 * cannot be called. So each name carries a certificate of its own and both are
 * written into DNS, and `url` and `address` keep saying the same two things
 * they say on AWS.
 *
 * Capabilities become IAM bindings rather than policy documents, and they are
 * attached at the *resource* rather than at the principal. That is the shape of
 * Google's IAM and not a choice: there is nothing to hand a service account.
 * The one that needs care is the volume-bucket grant — Google has no wildcard
 * over resource names, so the role is granted at the project with a CEL
 * condition that puts the prefix back. Without that condition the API could
 * delete any bucket in the project, which is why `storage.ts` carries the
 * condition rather than leaving it to be written here.
 */

import type { Api, ApiCapability, ApiDependencies, ApiProvider, ApiRequest } from '../../api.ts'
import { publicHostsFor } from '../../api.ts'
import { basename, dirname } from 'node:path'
import { CACHE_CA_PATH, CACHE_PASSWORD_VARIABLE, type CacheBinding } from '../../cache.ts'
import { CLICKHOUSE_PASSWORD_VARIABLE } from '../../clickhouse.ts'
import { DATABASE_PASSWORD_VARIABLE, type DatabaseBinding } from '../../database.ts'
import type { Placement } from '../../network.ts'
import { runnerDataDiskPrefix } from '../../runners.ts'
import type { StorageBinding } from '../../storage.ts'
import { CLOUDRUN_EXECUTION_ENVIRONMENT } from './cloudrun.ts'
import { containerEnvironment, secretIdOf } from './secret-env.ts'
import { VOLUME_OBJECT_ACCESS_ROLE } from './storage.ts'
import { instanceFor } from 'naming'
import { certificateNameFor, internalAuthorizationNameFor } from './certificate-name.ts'

const onGcp = (storage: { binding: StorageBinding }): Extract<StorageBinding, { cloud: 'gcp' }> => {
  if (storage.binding.cloud !== 'gcp') throw new Error(`The GCP API was handed ${storage.binding.cloud} storage`)
  return storage.binding
}

/**
 * The one name Cloud Run accepts for a Cloud SQL volume, and the directory it
 * appears under. Reserved by the platform: anything else is refused with
 * `Cloud SQL volume must be named 'cloudsql'`.
 */
const CLOUD_SQL_VOLUME = 'cloudsql'

/*
 * The per-instance request concurrency, pinned to the number Cloud Run would
 * otherwise derive. Left unset, the platform decides it from the requested
 * CPU — eighty at a vCPU or more, one request at a time below one — so serving
 * behavior would follow container sizing: resize this container under a vCPU
 * and its traffic silently serializes. Stated here, the number is the number
 * whatever the instance asks for. This is the API's pin and the worker's only
 * through the template they share; the other Cloud Run services keep the
 * platform's default.
 */
const CLOUDRUN_MAX_CONCURRENCY = 80

/**
 * The control plane's sizing on the B2000 benchmark stage, and nothing else.
 *
 * `benchmark/b2000` only. The 2000-box benchmark drives bursts of box
 * lifecycle calls at `api.<domain>`, and the hand-set Cloud Run configuration
 * this encodes — five warm instances scaling to ten, 320 concurrent requests
 * per instance, and `DB_POOL_MAX=25` (in `src/stack-env.ts`) — is what keeps
 * that burst from queueing behind a cold start or the 80-request pin. The
 * stage is the only stage that runs this, and this provider is only reached
 * by GCP stages, so gating on the stage name here admits no other environment.
 */
export const benchmarkSizingFor = (stage: string): { minInstances: number; maxInstances: number; concurrency: number } | null =>
  stage === 'stage' ? { minInstances: 5, maxInstances: 10, concurrency: 320 } : null

/**
 * The two rules that let `api.<domain>` be called with and without `/api`.
 *
 * The container mounts its routes under `/api` — `apps/api` sets that prefix
 * globally, which is what lets one image serve the dashboard at `/` and the
 * control plane beside it. On `api.<domain>`, which serves nothing else, that
 * prefix carries no information and is repeated in every SDK profile and every
 * CLI URL: `https://api.<domain>/api/boxes`. The balancer puts it back instead,
 * so the address a client is handed is the host and nothing more.
 *
 * Both forms are served, and that is what the first rule is for. `/api/…` is
 * what every runner already booted with, what `edge.ts` hands the proxy, and
 * what every profile in the field holds; retiring it in the same change that
 * introduces the short form would break all of them at once. It also has to be
 * the *first* rule, because `/api/boxes` matches the catch-all as well — and
 * rewritten there it would ask the container for `/api/api/boxes`.
 *
 * The first rule also passes the MCP endpoint and its RFC 9728 metadata, the
 * routes `apps/api` keeps outside the prefix (`MCP_ROOT_ROUTES`) so that the
 * public URL is the OAuth resource. Each balancer can add exact root paths
 * that its backend also serves without the prefix.
 *
 * `prefixMatch: '/'` rather than a `/*` path rule: a path rule's wildcard is
 * documented only after a non-empty prefix, and a rewrite replaces exactly the
 * portion that matched — so `/` becomes `/api/` and `/boxes` becomes
 * `/api/boxes`.
 */
export const apiPrefixRouteRules = (service: $util.Input<string>, ...extraMatches: { fullPathMatch: string }[]) => [
  {
    priority: 1,
    matchRules: [
      { fullPathMatch: '/api' },
      { prefixMatch: '/api/' },
      { fullPathMatch: '/mcp' },
      { fullPathMatch: '/.well-known/oauth-protected-resource/mcp' },
      ...extraMatches,
    ],
    service,
  },
  {
    priority: 2,
    matchRules: [{ prefixMatch: '/' }],
    service,
    routeAction: { urlRewrite: { pathPrefixRewrite: '/api/' } },
  },
]

/** The path matcher those rules are attached under. */
const API_PATH_MATCHER = 'api'

/** The cache's CA: the volume that carries it, and the file inside it. */
const CACHE_CA_VOLUME = 'cache-ca'
const CACHE_CA_FILE = basename(CACHE_CA_PATH)

const onGcpCache = (cache: { binding: CacheBinding }): Extract<CacheBinding, { cloud: 'gcp' }> => {
  if (cache.binding.cloud !== 'gcp') throw new Error(`The GCP API was handed a ${cache.binding.cloud} cache`)
  return cache.binding
}

const onGcpDatabase = (database: { binding: DatabaseBinding }): Extract<DatabaseBinding, { cloud: 'gcp' }> => {
  if (database.binding.cloud !== 'gcp') throw new Error(`The GCP API was handed a ${database.binding.cloud} database`)
  return database.binding
}

/** One capability, as the bindings it becomes. Each returns its own resources. */
const bindingsFor = ({
  capability,
  index,
  project,
  diskZones,
  member,
  bucketName,
}: {
  capability: ApiCapability
  index: number
  project: string
  /** The zone the runner data disks live in, which the disk grant's prefix names. */
  diskZones: string[]
  member: $util.Output<string>
  bucketName: $util.Output<string>
}): any[] => {
  const principal = member.apply((email: string) => `serviceAccount:${email}`)
  switch (capability.kind) {
    case 'list-own-bucket':
      // On the bucket itself, which needs no condition: it already names
      // exactly one resource.
      return [
        new gcp.storage.BucketIAMMember(`ApiCapability${index}`, {
          bucket: bucketName,
          role: onGcp(capability.storage).listGrant,
          member: principal,
        }),
      ]
    case 'manage-app-source':
      return [
        new gcp.storage.BucketIAMMember(`ApiCapability${index}`, {
          bucket: bucketName,
          role: 'roles/storage.objectAdmin',
          member: principal,
          condition: {
            title: 'cloud-app-source',
            expression: bucketName.apply(
              (name: string) => `resource.name.startsWith("projects/_/buckets/${name}/objects/cloud-apps/")`,
            ),
          },
        }),
      ]
    case 'manage-volume-buckets': {
      const storage = onGcp(capability.storage)
      return [
        new gcp.projects.IAMMember(`ApiCapability${index}`, {
          project,
          role: storage.lifecycleGrant,
          member: principal,
          // The prefix, as this cloud is able to express it. See the note above.
          condition: storage.volumeCondition,
        }),
      ]
    }
    case 'manage-checkpoint-archives':
      // Object access on the checkpoint bucket alone: the API deletes archives
      // and never touches the bucket itself.
      return [
        new gcp.storage.BucketIAMMember(`ApiCapability${index}`, {
          bucket: capability.checkpoints.bucket,
          role: 'roles/storage.objectUser',
          member: principal,
        }),
      ]
    case 'vend-volume-credentials':
      // Google's equivalent of assuming a role: the API mints a short-lived
      // token for the vending account and scopes it to one organization.
      return [
        new gcp.serviceaccount.IAMMember(`ApiCapability${index}`, {
          serviceAccountId: onGcp(capability.storage).credentialVending.serviceAccount.apply(
            (email: string) => `projects/${project}/serviceAccounts/${email}`,
          ),
          role: 'roles/iam.serviceAccountTokenCreator',
          member: principal,
        }),
      ]
    case 'read-telemetry':
      // The reader password reaches the container by reference, so the account
      // has to be allowed to resolve that reference. Named per secret rather
      // than granted at the project: nothing else in Secret Manager.
      return capability.clickhouse.active
        ? [
            new gcp.secretmanager.SecretIamMember(`ApiCapability${index}`, {
              project,
              secretId: capability.clickhouse.reader.passwordRef.apply((reference: string) => secretIdOf(reference)),
              role: 'roles/secretmanager.secretAccessor',
              member: principal,
            }),
          ]
        : []
    case 'read-secret':
      return [
        new gcp.secretmanager.SecretIamMember(`ApiCapability${index}`, {
          project,
          secretId: capability.ref.apply((reference: string) => secretIdOf(reference)),
          role: 'roles/secretmanager.secretAccessor',
          member: principal,
        }),
      ]
    case 'write-registry-credentials': {
      // Both at the project, because the API creates these secrets at run
      // time and a per-secret binding would need `setIamPolicy`, with which
      // the API could grant itself the read it is denied. The create stands
      // unconditioned for the reason `registry-credentials.ts` gives.
      const { createRole, writeRole, condition } = capability.store.binding
      return [
        new gcp.projects.IAMMember(`ApiCapability${index}Create`, {
          project,
          role: createRole,
          member: principal,
        }),
        new gcp.projects.IAMMember(`ApiCapability${index}Write`, {
          project,
          role: writeRole,
          member: principal,
          condition,
        }),
      ]
    }
    case 'read-filestore-instances':
      return capability.projects.map(
        (filestoreProject) =>
          new gcp.projects.IAMMember(
            `ApiFilestoreViewer-${filestoreProject}`,
            {
              project: filestoreProject,
              role: 'roles/file.viewer',
              member: principal,
            },
            {
              aliases: [{ name: `ApiCapability${index}FilestoreViewer-${filestoreProject}` }],
            },
          ),
      )
    case 'resize-runner-disks': {
      /*
       * Two custom roles because no predefined role is this narrow: the
       * narrowest that carries `compute.disks.update` also carries create and
       * delete, and a runaway resizer's ceiling must be "bigger disk, more
       * money" and nothing past it. One role for the disks, one for the
       * operations that confirm them — and the disk role is bounded by a CEL
       * prefix to this stage's data disks, where the operation role stays
       * unconditional because an operation is not a Disk resource and a name
       * prefix matches nothing on it.
       *
       * The prefix is derived from the same function the disks are created
       * under, so the grant and the resources it bounds cannot be spelled a
       * second time. A prefix that matched nothing would be no grant and no
       * error — the first resize 403ing hours later, which is the failure this
       * derivation exists to keep out.
       */
      const roleIdFor = (role: string): string => {
        const id = `${$app.name}_${$app.stage}_${role}`.replace(/[^a-zA-Z0-9_.]/g, '_')
        if (id.length > 64) throw new Error(`The custom role id "${id}" is ${id.length} characters and the limit is 64`)
        return id
      }
      /*
       * No `protect`, on purpose, matching the registry credential roles —
       * the other custom roles the API holds, and the closest thing to a
       * precedent for these. A role holds no state: if it is deleted out of
       * band, the next deploy recreates it from this declaration; what
       * `protect` would add is a refusal when a deploy itself deletes one
       * (a rename, say), and that window — the binding dangling until the
       * role exists again, the first resize 403ing — is one the registry
       * roles have lived with since they shipped, now watched by an alarm
       * rather than a deletion guard.
       */
      const resizer = new gcp.projects.IAMCustomRole(`ApiCapability${index}DiskResizerRole`, {
        project,
        roleId: roleIdFor('runner_disk_resizer'),
        title: `Grow runner data disks (${$app.stage})`,
        permissions: ['compute.disks.get', 'compute.disks.update'],
      })
      const operations = new gcp.projects.IAMCustomRole(`ApiCapability${index}DiskOperationReaderRole`, {
        project,
        roleId: roleIdFor('runner_disk_operation_reader'),
        title: `Read runner disk operations (${$app.stage})`,
        permissions: ['compute.zoneOperations.get'],
      })
      const diskPrefix = runnerDataDiskPrefix({ app: $app.name, stage: $app.stage })
      const matches = diskZones.map(zone => `resource.name.startsWith("projects/${project}/zones/${zone}/disks/${diskPrefix}")`)
      return [
        resizer,
        operations,
        new gcp.projects.IAMMember(`ApiCapability${index}DiskResize`, {
          project,
          role: resizer.name,
          member: principal,
          condition: {
            title: 'runner-data-disks-only',
            description: `Disks named ${runnerDataDiskPrefix({ app: $app.name, stage: $app.stage })}*`,
            expression: `resource.type == "compute.googleapis.com/Disk" && ${matches.length === 1 ? matches[0] : `(${matches.join(' || ')})`}`,
          },
        }),
        new gcp.projects.IAMMember(`ApiCapability${index}DiskOperations`, {
          project,
          role: operations.name,
          member: principal,
        }),
      ]
    }
  }
}

export const gcpApiProvider =
  ({
    dependencies,
    project,
    region,
    zone,
    diskZones,
    domain,
    dashboardDomain,
    callers,
    zoneId,
    network,
    runnerAccount,
  }: {
    dependencies: ApiDependencies
    project: string
    region: string
    /** The zone the runner data disks live in, which the disk grant is bounded to. */
    zone: string
    diskZones?: string[]
    /** The stage's own domain. `api.<domain>` is where this answers. */
    domain: string
    /** Where the dashboard is served, or null for the stage domain itself. */
    dashboardDomain: string | null
    /** The identities allowed to invoke it. The proxy and the runner. */
    callers: $util.Output<string>[]
    /** The Cloudflare zone the record is written into. */
    zoneId: string
    /**
     * The network itself, for the two resources below that name one: the
     * internal balancer's forwarding rule and the runner's egress rule. A
     * placement carries only a subnetwork, and neither is derivable from the
     * other by string surgery — the same reason `edge.ts` is handed it.
     */
    network: $util.Output<string>
    /** The runner's identity, which the egress rule below is keyed on. */
    runnerAccount: $util.Output<string>
  }): ApiProvider =>
  (request: ApiRequest): Api => {
    const placement = dependencies.placement as Extract<Placement, { cloud: 'gcp' }>
    const storage = onGcp(dependencies.storage)
    /*
     * The two names this balancer answers on, asked of the one function that
     * composes them. `api-environment.ts` asks the same function for
     * `DASHBOARD_URL` and `DASHBOARD_BASE_API_URL`, and two places deriving
     * them is two places they can disagree — which is a dashboard calling a
     * name the balancer does not serve, with nothing failing at deploy time to
     * say so.
     */
    const hosts = publicHostsFor({ domain, dashboardDomain })
    const apiHost = hosts.api
    const benchmarkSizing = benchmarkSizingFor($app.stage)
    const maxInstanceCount = benchmarkSizing ? benchmarkSizing.maxInstances : request.maxInstances
    const minInstanceCount = benchmarkSizing
      ? benchmarkSizing.minInstances
      : (request.minInstances ?? (request.environment.CI_GITHUB_APP_CLIENT_ID ? 1 : undefined))
    const certificateMap = instanceFor({ app: $app.name, stage: $app.stage, artifact: 'proxy' })
    const { number: projectNumber } = gcp.organizations.getProjectOutput({ projectId: project })
    const role = new gcp.projects.IAMCustomRole('CustomDomainRuntimeRole', {
      project,
      roleId: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'custom_domains' }).replaceAll('-', '_'),
      title: 'Reconcile customer domain certificates',
      permissions: [
        'certificatemanager.dnsauthorizations.create',
        'certificatemanager.dnsauthorizations.get',
        'certificatemanager.dnsauthorizations.delete',
        'certificatemanager.certs.create',
        'certificatemanager.certs.get',
        'certificatemanager.certs.delete',
        'certificatemanager.certs.use',
        'certificatemanager.dnsauthorizations.use',
        'certificatemanager.certmapentries.create',
        'certificatemanager.certmapentries.get',
        'certificatemanager.certmapentries.delete',
      ],
    })
    const customDomainGrant = new gcp.projects.IAMMember('CustomDomainRuntimeGrant', {
      project,
      role: role.name,
      member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
      condition: {
        title: 'customer-domain-resources-only',
        // Certificate Manager also evaluates create against the new resource's name.
        expression: projectNumber.apply((number: string) =>
          [project, number]
            .flatMap((id) =>
              [
                'certificates/byo-',
                'dnsAuthorizations/byo-',
                `certificateMaps/${certificateMap}/certificateMapEntries/byo-`,
              ].map((path) => `resource.name.startsWith(${JSON.stringify(`projects/${id}/locations/global/${path}`)})`),
            )
            .join(' || '),
        ),
      },
    })
    const queryRole = new gcp.projects.IAMCustomRole('CustomDomainQueryRole', {
      project,
      roleId: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'custom_domain_queries' }).replaceAll(
        '-',
        '_',
      ),
      title: 'Read customer domain project and operations',
      permissions: ['resourcemanager.projects.get', 'certificatemanager.operations.get'],
    })
    const customDomainQueryGrant = new gcp.projects.IAMMember('CustomDomainQueryGrant', {
      project,
      role: queryRole.name,
      member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
    })

    /*
     * Every name this container is handed by reference, in one place.
     *
     * One list, because the grants below are derived from it. They used not to
     * be: the capability list granted what a capability named, and these three
     * were added straight into the container's environment beside it — so the
     * two passwords the stack itself mints were delivered to a service account
     * that had never been allowed to read them. Cloud Run does not start such a
     * revision and does not fail quietly either; it refuses the create with
     * `Permission denied on secret: …-cache-password`, ninety seconds in.
     */
    const addresses: Record<string, $util.Input<string>> = {
      ...request.secrets,
      [DATABASE_PASSWORD_VARIABLE]: dependencies.database.binding.passwordRef,
      [CACHE_PASSWORD_VARIABLE]: dependencies.cache.binding.passwordRef,
      ...(dependencies.clickhouse.active
        ? { [CLICKHOUSE_PASSWORD_VARIABLE]: dependencies.clickhouse.reader.passwordRef }
        : {}),
    }

    /*
     * Read access to every secret this container is handed, by either channel.
     *
     * `addresses` is what arrives as an environment reference; the cache's CA
     * arrives as a *mounted file*, and Cloud Run resolves that one just as
     * strictly — `Permission denied on secret: …-cache-ca` refuses the revision
     * exactly as a missing env grant does. Deriving the grants from the env
     * list alone was the first version of this and it missed the mount, which
     * is the same defect twice: one list of what is handed over, and the grants
     * follow from it.
     */
    const handedOver: Record<string, $util.Input<string>> = {
      ...addresses,
      [CACHE_CA_VOLUME]: onGcpCache(dependencies.cache).caRef,
    }
    const readable = Object.keys(handedOver).map(
      (name) =>
        new gcp.secretmanager.SecretIamMember(`ApiSecretAccess-${name}`, {
          project,
          secretId: $util
            .output(handedOver[name] as $util.Input<string>)
            .apply((reference: string) => secretIdOf(reference)),
          role: 'roles/secretmanager.secretAccessor',
          member: placement.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
        }),
    )

    const serviceArgs = {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api' }),
      project,
      location: region,
      labels: { stage: $app.stage },
      /*
       * The ingress *is* the restriction. Read the note on `publicInvoker`
       * below before widening this: the two are one decision, and a value
       * here that admits the internet turns that binding into a public API.
       */
      ingress: 'INGRESS_TRAFFIC_INTERNAL_LOAD_BALANCER',
      // A rename is a delete and a create, and the provider defaults this on
      // and reads the value held in state — so it refuses the delete half.
      // Left on, the first rename of this service costs two applies.
      deletionProtection: false,
      ...(minInstanceCount !== undefined || maxInstanceCount !== undefined
        ? { scaling: { minInstanceCount, ...(maxInstanceCount !== undefined ? { maxInstanceCount } : {}) } }
        : {}),
      template: {
        executionEnvironment: CLOUDRUN_EXECUTION_ENVIRONMENT,
        maxInstanceRequestConcurrency: benchmarkSizing ? benchmarkSizing.concurrency : CLOUDRUN_MAX_CONCURRENCY,
        ...(maxInstanceCount !== undefined ? { scaling: { maxInstanceCount } } : {}),
        serviceAccount: placement.serviceAccount,
        /*
         * The Cloud SQL proxy the platform builds in, as a volume.
         *
         * `cloudsql` is the only name Cloud Run takes for it — *"Cloud SQL
         * volume must be named 'cloudsql'"* — and the mount path is the same
         * word. Mounting is not by itself a route: the proxy's traffic rides
         * this service's own VPC egress and the instance needs
         * `enablePrivatePathForGoogleCloudServices`, or the socket is present
         * and accepts nothing. Both are set; `database.ts` carries the flag.
         */
        volumes: [
          {
            name: CLOUD_SQL_VOLUME,
            cloudSqlInstance: { instances: [onGcpDatabase(dependencies.database).connectionName] },
          },
          /*
           * The cache's CA, as a file rather than a value.
           *
           * Memorystore signs with a certificate no image trusts and has no
           * platform proxy to hide behind, so the certificate has to reach
           * the container. `apps/api` builds its Redis TLS options as a bare
           * `tls: {}` and has nowhere to put a CA — but Node reads
           * `NODE_EXTRA_CA_CERTS` and adds what it finds to the default
           * store, so a mounted file solves it without an application change.
           */
          {
            name: CACHE_CA_VOLUME,
            secret: {
              secret: onGcpCache(dependencies.cache).caRef.apply((reference: string) => secretIdOf(reference)),
              items: [{ version: 'latest', path: CACHE_CA_FILE }],
            },
          },
        ],
        /*
         * An hour, matching `apps/api`'s own keep-alive and the AWS load
         * balancer's idle timeout: an exec attach that idles through a pause
         * must not be closed under it. This is the only place a Cloud Run
         * request deadline can be set — the balancer in front refuses to hold
         * one — and the default is five minutes.
         */
        timeout: '3600s',
        /*
         * The subnet is what gets this service to a runner. Its packets leave
         * with no service account and no label a rule can match, so the rule
         * that admits them names the range they come from — see
         * `CLOUDRUN_EGRESS_CIDR`. Egress anywhere else and every `/v1/boxes/*`
         * route times out against a healthy host.
         */
        vpcAccess: {
          egress: 'PRIVATE_RANGES_ONLY',
          networkInterfaces: [{ subnetwork: placement.egressSubnetwork }],
        },
        containers: [
          {
            image: request.image,
            resources: {
              cpuIdle: false,
              ...(request.instance && {
                limits: { cpu: String(request.instance.cpu), memory: `${request.instance.memoryMiB}Mi` },
              }),
            },
            ports: { name: 'http1', containerPort: request.port },
            volumeMounts: [
              { name: CLOUD_SQL_VOLUME, mountPath: `/${CLOUD_SQL_VOLUME}` },
              { name: CACHE_CA_VOLUME, mountPath: dirname(CACHE_CA_PATH) },
            ],
            startupProbe: { httpGet: { path: '/api/health', port: request.port }, failureThreshold: 30 },
            livenessProbe: { httpGet: { path: '/api/health', port: request.port } },
            envs: containerEnvironment({
              values: {
                ...request.environment,
                CUSTOM_DOMAIN_GCP_PROJECT: project,
                // The edge creates and attaches the map with this same resource name.
                CUSTOM_DOMAIN_GCP_CERTIFICATE_MAP: certificateMap,
              },
              addresses,
            }),
          },
        ],
      },
    }
    const service = new gcp.cloudrunv2.Service('Api', serviceArgs, {
      /*
       * The grants above among them. Cloud Run resolves every `secretKeyRef`
       * while creating the revision, so a binding that lands a moment later is
       * a binding that lands after the refusal.
       */
      dependsOn: [...dependencies.waitFor, customDomainGrant, customDomainQueryGrant, ...readable],
    })

    const invokers = callers.map(
      (member, index) =>
        new gcp.cloudrunv2.ServiceIamMember(`ApiInvoker${index}`, {
          project,
          location: region,
          name: service.name,
          role: 'roles/run.invoker',
          member: member.apply((email: string) => `serviceAccount:${email}`),
        }),
    )

    /*
     * The one grant that looks wrong and is not, so it says why here.
     *
     * Cloud Run checks IAM on *every* request, and a load balancer carries no
     * identity token — there is nothing in a serverless NEG that signs as
     * anybody. Named invokers therefore authorise the proxy and the runner when
     * they call the service directly, and authorise nothing at all for the path
     * every browser and SDK actually takes: through the load balancer, which
     * arrives unauthenticated and is refused 403.
     *
     * So the invoker is `allUsers` and the *ingress* above is the whole
     * restriction. That is not a loosening of the AWS model, it is the port of
     * it: there the API sat behind a security group with no per-request
     * authorization either, and reachability was the boundary. It is written as
     * one pair on purpose — widening `ingress` beside this line is a one-word
     * edit that publishes the control plane to the internet.
     */
    const publicInvoker = new gcp.cloudrunv2.ServiceIamMember('ApiLoadBalancerInvoker', {
      project,
      location: region,
      name: service.name,
      role: 'roles/run.invoker',
      member: 'allUsers',
    })

    /*
     * What a vended token may do inside one volume bucket.
     *
     * The mirror of the AWS side's `S3AccessRolePolicy`: this is the ceiling,
     * and the per-organization condition the API attaches when it mints a token
     * narrows it further. Effective access is the intersection.
     */
    const vendingCeiling = new gcp.projects.IAMMember('VolumeAccessCeiling', {
      project,
      role: VOLUME_OBJECT_ACCESS_ROLE,
      member: storage.credentialVending.serviceAccount.apply((email: string) => `serviceAccount:${email}`),
      condition: storage.volumeCondition,
    })

    const granted = request.capabilities.flatMap((capability, index) =>
      bindingsFor({
        capability,
        index,
        project,
        diskZones: diskZones?.length ? diskZones : [zone],
        member: placement.serviceAccount,
        bucketName: dependencies.storage.name,
      }),
    )

    const worker = new gcp.cloudrunv2.Service(
      'CloudAppWorker',
      {
        ...serviceArgs,
        name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'app-worker' }),
        ingress: 'INGRESS_TRAFFIC_INTERNAL_ONLY',
        scaling: { minInstanceCount: 1, maxInstanceCount: 1 },
        template: {
          ...serviceArgs.template,
          // The benchmark concurrency is the API's, not the worker's: the
          // worker polls lazily behind no balancer, and inheriting the
          // benchmark pin would size it for traffic it never takes.
          maxInstanceRequestConcurrency: CLOUDRUN_MAX_CONCURRENCY,
          scaling: { minInstanceCount: 1, maxInstanceCount: 1 },
          containers: serviceArgs.template.containers.map((container) => ({
            ...container,
            resources: { ...container.resources, cpuIdle: false },
            envs: containerEnvironment({
              // The worker inherits the API's environment wholesale, stage
              // config included. It polls lazily, so the API's retained
              // 20-connection floor would double steady-state pool usage
              // against the same database (40 connections per Api+worker
              // pair) and exhaust small Cloud SQL tiers on boot; force the
              // floor off rather than trusting every stage to unset
              // DB_POOL_MIN for this service. The aggressive warmup, which
              // would hold the worker's whole ceiling, goes with it.
              values: {
                ...request.environment,
                CLOUD_APP_PROCESS_ROLE: 'worker',
                RUN_MIGRATIONS: 'false',
                DB_POOL_MIN: '0',
                DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'false',
              },
              addresses,
            }),
          })),
        },
      },
      { dependsOn: [service, ...dependencies.waitFor, ...readable, ...granted] },
    )

    /*
     * The global load balancer: a serverless network endpoint group pointing at
     * the service, a backend, a URL map, a managed certificate and a forwarding
     * rule. Five resources for what an ALB does in one, which is simply how
     * this cloud spells it.
     */
    const endpointGroup = new gcp.compute.RegionNetworkEndpointGroup('ApiEndpointGroup', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-neg' }),
      project,
      region,
      networkEndpointType: 'SERVERLESS',
      cloudRun: { service: service.name },
    })
    const internalRoutePolicy = new gcp.compute.SecurityPolicy('ApiInternalRoutePolicy', {
      project,
      rules: [
        {
          priority: 100,
          action: 'deny(403)',
          match: {
            expr: { expression: "request.path.urlDecode().lower().matches('^(?:/api)?/internal(?:/|$)')" },
          },
        },
        {
          priority: 110,
          action: 'throttle',
          match: {
            expr: { expression: "request.path.urlDecode().lower().matches('^(?:/api)?/apps/auth(?:/|$)')" },
          },
          rateLimitOptions: {
            conformAction: 'allow',
            enforceOnKey: 'IP',
            exceedAction: 'deny(429)',
            rateLimitThreshold: { count: 120, intervalSec: 60 },
          },
        },
        {
          priority: 2147483647,
          action: 'allow',
          match: {
            versionedExpr: 'SRC_IPS_V1',
            config: { srcIpRanges: ['*'] },
          },
        },
      ],
    })
    const backend = new gcp.compute.BackendService('ApiBackend', {
      securityPolicy: internalRoutePolicy.id,
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api' }),
      project,
      loadBalancingScheme: 'EXTERNAL_MANAGED',
      protocol: 'HTTPS',
      backends: [{ group: endpointGroup.id }],
      /*
       * No `timeoutSec`. A backend service fronting a serverless network
       * endpoint group refuses one outright — *"Timeout sec is not supported for
       * a backend service with Serverless network endpoint groups"* — because
       * the request deadline for a Cloud Run backend is Cloud Run's own. It is
       * set on the service's template above, and the AWS side's hour lives
       * there rather than being quietly lost here.
       */
    })
    const urlMap = new gcp.compute.URLMap('ApiUrlMap', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api' }),
      project,
      // The dashboard's host, served exactly as the container mounts it: the
      // SPA at `/`, and the dashboard's own calls at `/api`.
      defaultService: backend.id,
      // The control plane's host, which is the one the prefix is put back on.
      hostRules: [{ hosts: [apiHost], pathMatcher: API_PATH_MATCHER }],
      pathMatchers: [
        { name: API_PATH_MATCHER, defaultService: backend.id, routeRules: apiPrefixRouteRules(backend.id) },
      ],
    })
    /*
     * One certificate per name, both on the same proxy.
     *
     * Not one certificate covering both, which is what this was. A managed
     * certificate is issued only once *every* domain on it validates, and the
     * balancer has nothing to present until then — so the slower name decides
     * when the faster one is served. That is not a hypothetical: moving the
     * dashboard onto `app.<domain>` took the control plane down with it. The
     * balancer's `api.<domain>` had validated within minutes and sat unserved
     * behind a name that had never existed before, with the public API dark the
     * whole time and nothing wrong with it.
     *
     * Split, each name provisions on its own, fails on its own, and a stage that
     * moves one of them re-issues only that one.
     *
     * Getting here is not free. The first apply after the split replaces the
     * certificate that covered both names, so both re-issue once and the
     * balancer presents neither until each is ACTIVE. That gap is paid once, by
     * a stage that already has a combined certificate; what it buys is that no
     * later move of one name can darken the other.
     *
     * The name carries the domain, and the replacement is a create first. A
     * managed certificate's domains are immutable, so changing one replaces the
     * certificate — and this provider deletes before it creates. The target
     * proxy below still references the old one at that moment, so the delete is
     * refused and the stage is left with a certificate it cannot remove and a
     * replacement it cannot create. Naming each after its domain lets both
     * exist at once, and `deleteBeforeReplace: false` is what puts the delete
     * last.
     */
    const certificateFor = (logical: string, artifact: string, host: string) =>
      new gcp.compute.ManagedSslCertificate(
        logical,
        {
          name: certificateNameFor({
            key: host,
            base: instanceFor({ app: $app.name, stage: $app.stage, artifact }),
          }),
          project,
          managed: { domains: [host] },
        },
        { deleteBeforeReplace: false },
      )
    const certificate = certificateFor('ApiCertificate', 'api', apiHost)
    const dashboardCertificate = certificateFor('ApiDashboardCertificate', 'api-dashboard', hosts.dashboard)
    const proxy = new gcp.compute.TargetHttpsProxy('ApiHttpsProxy', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api' }),
      project,
      urlMap: urlMap.id,
      // The control plane's first, because the head of this list is what a
      // client that sends no SNI is given — and that client is an SDK or a CLI
      // rather than a browser.
      sslCertificates: [certificate.id, dashboardCertificate.id],
    })
    const address = new gcp.compute.GlobalAddress('ApiAddress', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api' }),
      project,
    })
    const forwarding = new gcp.compute.GlobalForwardingRule('ApiForwardingRule', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api' }),
      project,
      target: proxy.id,
      portRange: '443',
      ipAddress: address.address,
      loadBalancingScheme: 'EXTERNAL_MANAGED',
    })

    /*
     * The two DNS records, written into Cloudflare rather than Cloud DNS.
     *
     * The zone is not Google's on either cloud, which is the one part of the
     * front door that did not have to be replaced. Proxying is off: Google's
     * managed certificate is validated by reaching this address directly, and a
     * proxied record answers from Cloudflare instead — so the certificate would
     * never leave `PROVISIONING`. Both names need a record for the same reason:
     * a managed certificate provisions per domain, and one that does not resolve
     * to this balancer holds the whole certificate in `FAILED_NOT_VISIBLE`.
     */
    const record = new cloudflare.Record('ApiRecord', {
      zoneId,
      name: hosts.dashboard,
      type: 'A',
      content: address.address,
      proxied: false,
      ttl: 60,
    })
    const apiRecord = new cloudflare.Record('ApiHostRecord', {
      zoneId,
      name: apiHost,
      type: 'A',
      content: address.address,
      proxied: false,
      ttl: 60,
    })

    /*
     * The same control plane, reached without leaving the network.
     *
     * Everything above is the public front door: a global balancer on an
     * anycast address, and two Cloudflare records pointing at it. A runner is a
     * VM in this VPC with no address of its own, so `api.<domain>` sends its
     * registration and every poll out through Cloud NAT to that public address
     * and back in — for two workloads a subnet apart.
     *
     * A regional internal balancer in front of the same service, and a private
     * zone that answers for `api.<domain>` inside this network alone, keeps the
     * call on the wire it never had to leave. The hostname does not change, and
     * that is the whole reason it is built this way rather than by handing the
     * runner Cloud Run's own `run.app` address: `BOXLITE_API_URL` is written
     * into a host's systemd unit at first boot and `runner-update.ts` replaces
     * only the binary, so a name this stack does not own becomes a name no
     * existing host can be told about. Keeping the name means every host —
     * including one created before any of this existed — resolves it to the
     * address below the moment the zone is there.
     */
    const internalEndpointGroup = new gcp.compute.RegionNetworkEndpointGroup('ApiInternalEndpointGroup', {
      // Its own group rather than the public balancer's. A serverless group
      // costs nothing, and one shared between an `EXTERNAL_MANAGED` and an
      // `INTERNAL_MANAGED` backend ties the internal path's lifecycle to the
      // public one's for no gain.
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal-neg' }),
      project,
      region,
      networkEndpointType: 'SERVERLESS',
      cloudRun: { service: service.name },
    })
    const internalBackend = new gcp.compute.RegionBackendService('ApiInternalBackend', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
      project,
      region,
      loadBalancingScheme: 'INTERNAL_MANAGED',
      protocol: 'HTTPS',
      backends: [{ group: internalEndpointGroup.id }],
      // No `timeoutSec`, for the reason the public backend gives above: a
      // serverless group's request deadline is Cloud Run's own.
    })
    const internalUrlMap = new gcp.compute.RegionUrlMap('ApiInternalUrlMap', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
      project,
      region,
      defaultService: internalBackend.id,
      /*
       * The same two forms the public balancer answers.
       *
       * This one serves `api.<domain>` and nothing else, so every host matches.
       * Not decoration: inside the network that name resolves here, and leaving
       * the rewrite off would make one hostname behave one way from a runner
       * and another from anywhere else.
       */
      hostRules: [{ hosts: ['*'], pathMatcher: API_PATH_MATCHER }],
      pathMatchers: [
        {
          name: API_PATH_MATCHER,
          defaultService: internalBackend.id,
          routeRules: apiPrefixRouteRules(internalBackend.id, {
            fullPathMatch: '/internal/v1/credentials/introspect',
          }),
        },
      ],
    })

    /*
     * A certificate for the same name, issued a second time and a different way.
     *
     * The `ManagedSslCertificate` above is a global resource and a regional
     * target proxy will not take one, so this path needs its own — and
     * Certificate Manager is the only issuer with a regional form. It proves
     * the domain through DNS rather than by being reached, which is what makes
     * it possible at all: nothing on the internet can reach this balancer, so
     * the reachability check the public certificate passes could never pass
     * here.
     *
     * The challenge record is published first. A certificate that starts
     * proving before the record exists does not fail, it waits out Google's
     * retry — which is a deploy that sits in `PROVISIONING` for no reason
     * anybody watching it can see.
     */
    /*
     * Named after its domain, for the reason the two certificates are.
     *
     * `domain` is immutable here as well, so changing the stage's domain
     * replaces this — and under a fixed name the replacement cannot be created
     * while the original still holds it, which makes the whole chain delete
     * first. The certificate below depends on this authorization, so a
     * delete-first here forces a delete-first there too, and that delete is
     * refused: the regional proxy still references the certificate. The stage
     * is then wedged exactly as `certificate-name.ts` describes, one resource
     * further up than the certificates it was written for.
     */
    const internalAuthorizationName = internalAuthorizationNameFor({
      app: $app.name,
      stage: $app.stage,
      host: apiHost,
    })
    const internalAuthorization = new gcp.certificatemanager.DnsAuthorization(
      'ApiInternalDnsAuthorization',
      {
        name: internalAuthorizationName,
        project,
        location: region,
        domain: apiHost,
      },
      { deleteBeforeReplace: false },
    )
    const internalChallenge = new cloudflare.Record('ApiInternalDnsAuthorizationRecord', {
      zoneId,
      name: internalAuthorization.dnsResourceRecords[0].name,
      type: internalAuthorization.dnsResourceRecords[0].type,
      content: internalAuthorization.dnsResourceRecords[0].data,
      proxied: false,
      ttl: 60,
    })
    // The name carries the domain and the delete comes last, for the reason
    // `certificate-name.ts` gives for the two certificates that already do it.
    const internalCertificate = new gcp.certificatemanager.Certificate(
      'ApiInternalCertificate',
      {
        /*
         * Keyed on the authorization, not on the host. `managed` is immutable,
         * so replacing that authorization replaces this certificate — and a
         * name that moved only with the domain would leave the replacement
         * refused under a name the original still holds, with the regional
         * proxy refusing the delete that would free it.
         */
        name: certificateNameFor({
          key: internalAuthorizationName,
          base: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
        }),
        project,
        location: region,
        managed: { domains: [apiHost], dnsAuthorizations: [internalAuthorization.id] },
      },
      { deleteBeforeReplace: false, dependsOn: [internalChallenge] },
    )
    const internalProxy = new gcp.compute.RegionTargetHttpsProxy('ApiInternalHttpsProxy', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
      project,
      region,
      urlMap: internalUrlMap.id,
      // A Certificate Manager certificate attaches by resource path, where the
      // load balancer's own kind attaches by id under `sslCertificates`. A
      // regional proxy takes one spelling or the other and refuses both.
      certificateManagerCertificates: [
        internalCertificate.id.apply((id: string) => `//certificatemanager.googleapis.com/${id}`),
      ],
    })
    /*
     * The address, out of the subnet this role's own resources sit in — which is
     * also where every client of it sits, the runners included. Deliberately not
     * `egressSubnetwork`: that one is the range a firewall rule names as a
     * source, and an address placed there moves the runners' target and widens
     * the rule. Reserved rather than left ephemeral for the same reason the
     * public one is: it is what a DNS record points at.
     */
    const internalAddress = new gcp.compute.Address('ApiInternalAddress', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
      project,
      region,
      addressType: 'INTERNAL',
      subnetwork: placement.subnetwork,
    })
    const internalForwarding = new gcp.compute.ForwardingRule('ApiInternalForwardingRule', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
      project,
      region,
      target: internalProxy.id,
      portRange: '443',
      ipAddress: internalAddress.address,
      loadBalancingScheme: 'INTERNAL_MANAGED',
      // The Envoys this rule runs on live in the network's `REGIONAL_MANAGED_PROXY`
      // subnet, which `network.ts` owns and every workload already waits on.
      network,
      subnetwork: placement.subnetwork,
    })

    /*
     * The private zone: the half that changes nothing and decides everything.
     *
     * `api.<domain>` keeps answering publicly — the Cloudflare record above is
     * untouched, and the dashboard and every SDK still reach the global
     * balancer. This zone is visible to this network and nowhere else, and
     * inside it the same name resolves to the internal address instead. A VM
     * resolves through the metadata server, which is authoritative for a bound
     * private zone and forwards nothing upstream, so the public record is not
     * queried at all rather than queried and overridden.
     *
     * Scoped to the one hostname rather than to `<domain>`: a zone for the
     * whole stack domain would shadow the dashboard and the box proxy in here
     * too, and neither has anything internal to be pointed at.
     */
    const internalZone = new gcp.dns.ManagedZone('ApiInternalZone', {
      name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'api-internal' }),
      project,
      dnsName: `${apiHost}.`,
      description: `${apiHost}, as reached from inside the network`,
      visibility: 'private',
      privateVisibilityConfig: { networks: [{ networkUrl: network }] },
    })
    const internalRecord = new gcp.dns.RecordSet('ApiInternalRecord', {
      project,
      managedZone: internalZone.name,
      name: `${apiHost}.`,
      type: 'A',
      ttl: 60,
      rrdatas: [internalAddress.address],
    })

    /*
     * And the fence: with the name resolving internally, the public address is
     * no longer a path a runner may take.
     *
     * Without this the internal route is a default rather than a guarantee.
     * Anything on the host that resolves through something other than the
     * metadata server — a container handed its own `--dns`, an address written
     * down somewhere — goes straight back out through Cloud NAT to the public
     * balancer, works perfectly, and says nothing. Denying the one destination
     * turns that into a refused connection at the host instead of a silent
     * hairpin through the internet.
     *
     * Scoped to this address alone, and not to the internet: a runner still
     * pulls images and downloads its own binary over that NAT, so a wider deny
     * is a host that cannot boot. And it is ordered after the internal path is
     * serving, or an update lands the fence while the only route still open is
     * the one it closes.
     *
     * It lives here rather than beside the runner's other rules in `network.ts`
     * because the address it names is created here — the same reason `edge.ts`
     * owns the rule that admits the balancer to the proxy hosts.
     */
    const runnerPublicDeny = new gcp.compute.Firewall(
      'RunnerDenyPublicApiFirewall',
      {
        name: instanceFor({ app: $app.name, stage: $app.stage, artifact: 'runner-deny-public-api' }),
        project,
        network,
        direction: 'EGRESS',
        priority: 1000,
        denies: [{ protocol: 'tcp', ports: ['443'] }],
        destinationRanges: [address.address.apply((ip: string) => `${ip}/32`)],
        targetServiceAccounts: [runnerAccount],
      },
      { dependsOn: [internalForwarding, internalRecord] },
    )

    return {
      // The same two things they mean on AWS: where the dashboard is served
      // from, and where the control plane is called.
      url: $util.output(`https://${hosts.dashboard}`),
      address: $util.output(`https://${apiHost}`),
      identity: placement.serviceAccount,
      // A log-based metric filters on the service's own name, which is what
      // this cloud's monitoring knows it by.
      metricTarget: service.name,
      ready: [
        service,
        worker,
        ...invokers,
        publicInvoker,
        ...readable,
        ...granted,
        customDomainGrant,
        customDomainQueryGrant,
        vendingCeiling,
        forwarding,
        record,
        apiRecord,
        // The internal path, which a runner created by this same deploy has to
        // find already serving: it registers itself at first boot.
        internalForwarding,
        internalRecord,
        runnerPublicDeny,
      ],
    }
  }
