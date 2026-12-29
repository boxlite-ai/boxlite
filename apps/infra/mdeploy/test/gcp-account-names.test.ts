import assert from 'node:assert/strict'
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import test from 'node:test'
import { NameError, SERVICE_ACCOUNT_LIMIT } from 'naming'
import type { WorkloadRole } from '../stack/network.ts'
import { gcpNetworkProvider } from '../stack/providers/gcp/network.ts'
import { unitEnvironmentBlock } from '../stack/runner-upgrade.ts'
import { recordServices } from './service-recording.ts'

const declared = JSON.parse(readFileSync(new URL('../../mstage.env.json', import.meta.url), 'utf8')) as {
  app: string
  appShort: string
}
const roles: Record<WorkloadRole, string> = {
  api: 'ApiServiceAccount',
  proxy: 'ProxyServiceAccount',
  'otel-collector': 'OtelServiceAccount',
  runner: 'RunnerServiceAccount',
  'registry-proxy': 'RegistryProxyServiceAccount',
}

const networkFor = (stage: string, appShort = declared.appShort) => {
  const placements: Record<string, string> = {}
  const resources = recordServices(declared.app, stage, () => {
    const network = gcpNetworkProvider({ project: 'boxlite-dev-project', region: 'us-east5', appShort })({
      internetEgress: true,
    })
    for (const role of Object.keys(roles) as WorkloadRole[]) {
      const placement = network.placementFor(role)
      assert.equal(placement.cloud, 'gcp')
      if (placement.cloud === 'gcp') placements[role] = String(placement.serviceAccount)
    }
  })
  return { resources, placements }
}

for (const stage of ['dev', 'prod', 'stage']) {
  test(`${stage} workload identities fit without changing role references`, () => {
    let built!: ReturnType<typeof networkFor>
    assert.doesNotThrow(() => {
      built = networkFor(stage)
    }, `${stage} network must construct valid account names`)
    const accounts = built.resources.filter((resource) => resource.kind === 'gcp.serviceaccount.Account')
    assert.deepEqual(accounts.map((account) => account.logical).sort(), Object.values(roles).sort())
    const ids = accounts.map((account) => account.args.accountId)
    assert.equal(new Set(ids).size, 5, 'each workload needs a distinct identity')
    for (const [role, logical] of Object.entries(roles)) {
      const account = accounts.find((resource) => resource.logical === logical)
      assert.ok(account)
      const artifact =
        stage === 'stage'
          ? (({ 'otel-collector': 'otel', 'registry-proxy': 'registry' } as Record<string, string>)[role] ?? role)
          : role
      assert.equal(account.args.accountId, `${declared.appShort}-${stage}-${artifact}-run`)
      assert.ok(account.args.accountId.length <= SERVICE_ACCOUNT_LIMIT)
      assert.match(account.args.accountId, /^[a-z][-a-z0-9]{4,28}[a-z0-9]$/)
      assert.equal(account.args.displayName, `BoxLite ${role} (${stage})`)
      assert.equal(built.placements[role], `${logical}:email`)
    }
    const internal = built.resources.find((resource) => resource.logical === 'InternalFirewall')
    assert.ok(internal)
    assert.deepEqual(internal.args.sourceServiceAccounts.map(String), [
      'ApiServiceAccount:email',
      'ProxyServiceAccount:email',
      'OtelServiceAccount:email',
    ])
    assert.deepEqual(internal.args.targetServiceAccounts.map(String), internal.args.sourceServiceAccounts.map(String))
    if (process.env.ACCOUNT_RECEIPTS)
      writeFileSync(join(process.env.ACCOUNT_RECEIPTS, `${stage}.json`), JSON.stringify(built, null, 2))
  })
}

test('stage aliases retain the shared length guard', () => {
  assert.throws(() => networkFor('stage', 'application-abbreviation-too-long'), NameError)
})

test('other long environment names retain their existing refusal', () => {
  assert.throws(() => networkFor('preview'), /is 33 characters and the limit is 30/)
})

for (const enabled of [false, true]) {
  test(`GCP scope and ingress follow the Runner IPv6 opt-in (${enabled})`, () => {
    const resources = recordServices(declared.app, 'dev', () => {
      const network = gcpNetworkProvider({project:'boxlite-dev-project',region:'us-east5',appShort:declared.appShort})({
        internetEgress: true, ...(enabled && {runnerExternalIpv6:true}),
      })
      const placement = network.placementFor('runner')
      assert.equal(placement.cloud, 'gcp')
      if (placement.cloud !== 'gcp') throw new Error('wrong provider')
      const cloudScope = String(placement.cloudScope)
      const scope = JSON.parse(Buffer.from(cloudScope, 'base64url').toString())
      assert.equal(scope.stage, 'dev')
      assert.equal(scope.runner_ipv6, enabled ? '2600:1900::/64' : undefined)
      assert.match(scope.runner, /^\d+\.\d+\.\d+\.\d+\/\d+$/)
      assert.equal(scope.version, 1)
      assert.deepEqual(Object.keys(scope).sort(), enabled
        ? ['runner', 'runner_ipv6', 'stage', 'version']
        : ['runner', 'stage', 'version'])
      const policy = unitEnvironmentBlock({apiUrl:'https://api.example.com',cloudScope})
      assert.ok(policy.includes('BOXLITE_GCP_NETWORK='+cloudScope))
      assert.throws(()=>unitEnvironmentBlock({apiUrl:'https://api.example.com',cloudScope:"bad'config"}))
    })
    const firewall = resources.find(r=>r.logical==='DenyIPv6IngressFirewall')
    assert.equal(!!firewall,enabled)
    if (firewall) {
      assert.deepEqual(firewall.args.sourceRanges,['::/0'])
      assert.deepEqual(firewall.args.denies,[{protocol:'all'}])
      assert.equal(firewall.args.priority,65534)
      assert.equal(firewall.args.direction,'INGRESS')
    }
    const subnet = resources.find((resource) => resource.logical === 'Subnetwork')
    assert.ok(subnet)
    assert.equal(subnet.args.stackType, enabled ? 'IPV4_IPV6' : undefined)
  })
}
