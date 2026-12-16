import { identityFor, instanceFor } from 'naming'
import type { Database } from '../../database.ts'
import { publicHostsFor } from '../../hosts.ts'
import { CLOUDRUN_EXECUTION_ENVIRONMENT, CLOUDRUN_MAX_CONCURRENCY } from './cloudrun.ts'
import { containerEnvironment, secretIdOf } from './secret-env.ts'
import { secretServerAlarms } from './alarms.ts'

/** The pinned version is the only part of either credential passed to the service graph. */
export function secretServerVersion(
  project: string,
  resource: string,
  artifact: string,
  data: $util.Input<string>,
): $util.Output<string> {
  const secret = new gcp.secretmanager.Secret(
    `SecretServer${resource}`,
    {
      project,
      secretId: instanceFor({ app: $app.name, stage: $app.stage, artifact }),
      replication: { auto: {} },
    },
    { protect: true },
  )
  return new gcp.secretmanager.SecretVersion(`SecretServer${resource}Value`, {
    secret: secret.id,
    secretData: $util.secret(data),
    deletionPolicy: 'ABANDON',
  }).name
}

export type SecretServerSettings = { channel?: string; fetchLimit?: string }

/** Both callers use the destination URL as the audience of their Google ID token. */
export function secretServerEndpoint(audience: string, uri: string, urls: readonly string[]): string {
  const endpoint = [uri, ...urls].find((url) => url === audience)
  if (!endpoint) throw new Error(`Cloud Run did not publish the Secret Server audience ${audience} as a serving URL`)
  return endpoint
}

export function deploySecretServer({
  project,
  region,
  appShort,
  domain,
  database,
  image,
  apiAccount,
  runnerAccount,
  subnetwork,
  settings,
  environment,
}: {
  project: string
  region: string
  appShort: string
  domain: string
  database: Database
  image: $util.Input<string>
  apiAccount: $util.Output<string>
  runnerAccount: $util.Output<string>
  subnetwork: $util.Output<string>
  settings: SecretServerSettings
  environment: string
}) {
  if (database.binding.cloud !== 'gcp' || !database.binding.secretServerUrlRef) {
    throw new Error('Secret Server requires the GCP boxlite_secrets database')
  }
  const connectionName = database.binding.connectionName
  const urlRef = database.binding.secretServerUrlRef
  const stage = $app.stage
  const name = (artifact: string) => instanceFor({ app: $app.name, stage, artifact })
  const runtime = new gcp.serviceaccount.Account('SecretServerAccount', {
    project,
    accountId: identityFor({ appShort, stage, artifact: 'secrets', action: 'run' }),
    displayName: `BoxLite Secret Server (${stage})`,
  })
  const member = $interpolate`serviceAccount:${runtime.email}`
  const client = new gcp.projects.IAMMember('SecretServerSqlClient', { project, role: 'roles/cloudsql.client', member })
  const masterKey = new random.RandomBytes('SecretServerMasterKey', { length: 32 }, { protect: true })
  const keyRef = secretServerVersion(project, 'Key', 'secret-master-key', masterKey.base64)
  const reads = Object.entries({ Key: keyRef, DatabaseUrl: urlRef }).map(
    ([id, ref]) =>
      new gcp.secretmanager.SecretIamMember(`SecretServerRead${id}`, {
        project,
        secretId: ref.apply(secretIdOf),
        role: 'roles/secretmanager.secretAccessor',
        member,
      }),
  )

  const projectNumber = gcp.organizations.getProjectOutput({ projectId: project }).number
  const service = (
    role: 'write' | 'fetch',
    logical: string,
    caller: $util.Output<string>,
    values: Record<string, $util.Input<string>>,
  ) => {
    const serviceName = name(`secret-${role}`)
    const audience = $interpolate`https://${serviceName}-${projectNumber}.${region}.run.app`
    const environmentValues = {
      ...values,
      ENVIRONMENT: environment,
      SECRET_SERVER_ROLE: role,
      SECRET_SERVER_AUTH_MODE: 'google',
      SECRET_SERVER_AUDIENCE: audience,
      SECRET_MASTER_KEY_ID: 'env:v1',
    }
    const revision = new gcp.cloudrunv2.Service(
      logical,
      {
        project,
        location: region,
        name: serviceName,
        labels: { stage },
        customAudiences: [audience],
        ingress: 'INGRESS_TRAFFIC_INTERNAL_ONLY',
        deletionProtection: false,
        scaling: { minInstanceCount: 1 },
        template: {
          // The runtime and concurrency every Cloud Run service here declares; see `cloudrun.ts`.
          executionEnvironment: CLOUDRUN_EXECUTION_ENVIRONMENT,
          maxInstanceRequestConcurrency: CLOUDRUN_MAX_CONCURRENCY,
          serviceAccount: runtime.email,
          scaling: { maxInstanceCount: 2 },
          vpcAccess: { egress: 'PRIVATE_RANGES_ONLY', networkInterfaces: [{ subnetwork }] },
          volumes: [{ name: 'cloudsql', cloudSqlInstance: { instances: [connectionName] } }],
          containers: [
            {
              image,
              ports: { containerPort: 8080 },
              envs: containerEnvironment({
                values: environmentValues,
                addresses: { DATABASE_URL: urlRef, SECRET_MASTER_KEY_BASE64: keyRef },
              }),
              volumeMounts: [{ name: 'cloudsql', mountPath: '/cloudsql' }],
              startupProbe: { httpGet: { path: '/ready', port: 8080 }, periodSeconds: 5, failureThreshold: 36 },
            },
          ],
        },
      },
      { dependsOn: [...database.ready, client, ...reads] },
    )
    const invoker = new gcp.cloudrunv2.ServiceIamBinding(`${logical}Invoker`, {
      project,
      location: region,
      name: revision.name,
      role: 'roles/run.invoker',
      members: [$interpolate`serviceAccount:${caller}`],
    })
    const url = $resolve([audience, revision.uri, revision.urls, invoker.id]).apply(([expected, uri, urls]) =>
      secretServerEndpoint(expected, uri, urls),
    )
    return { revision, url }
  }
  const write = service('write', 'SecretServerWrite', apiAccount, { SECRET_SERVER_ALLOWED_CALLERS: apiAccount })
  return {
    writeUrl: write.url,
    deployFetch(registry: $util.Output<string>) {
      const fetch = service('fetch', 'SecretServerFetch', runnerAccount, {
        SECRET_SERVER_ATTESTORS: 'gcp_iit',
        SECRET_SERVER_GCP_PROJECT: project,
        SECRET_SERVER_RUNNER_SERVICE_ACCOUNT: runnerAccount,
        SECRET_SERVER_RUNNER_REGISTRY: registry,
        SECRET_SERVER_INTROSPECTION_URL: `https://${publicHostsFor({ domain }).api}/internal/v1/credentials/introspect`,
      })
      if (settings.channel) {
        secretServerAlarms({
          project,
          api: name('api'),
          fetch: fetch.revision.name,
          channel: settings.channel,
          limit: settings.fetchLimit,
        })
      }
      // Scoped updates may see a discovery checkpoint newer than the successful Fetch rollout.
      const {
        template,
        latestReadyRevision,
        latestCreatedRevision,
        trafficStatuses,
        generation,
        observedGeneration,
        reconciling,
      } = fetch.revision
      const enrolledInstanceIds = $util
        .output({
          template,
          latestReadyRevision,
          latestCreatedRevision,
          trafficStatuses,
          generation,
          observedGeneration,
          reconciling,
        })
        .apply((service) => {
          const active = service.trafficStatuses.filter((target: { percent: number }) => target.percent > 0)
          const ready = service.latestReadyRevision
          if (
            service.reconciling ||
            !service.generation ||
            service.generation !== service.observedGeneration ||
            !ready ||
            ready !== service.latestCreatedRevision ||
            active.length !== 1 ||
            active[0].percent !== 100 ||
            active[0].revision?.split('/').pop() !== ready.split('/').pop()
          ) {
            throw new Error('Runner enrollment requires a ready Fetch revision serving all traffic')
          }
          const registry = service.template.containers[0]?.envs?.find(
            (env: { name: string }) => env.name === 'SECRET_SERVER_RUNNER_REGISTRY',
          )
          if (!registry?.value) throw new Error('The serving Fetch revision has no Runner registry')
          return Object.keys(JSON.parse(registry.value).gcp_iit)
        })
      return { url: fetch.url, enrolledInstanceIds }
    },
  }
}
