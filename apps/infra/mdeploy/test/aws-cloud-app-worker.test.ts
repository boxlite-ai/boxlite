import assert from 'node:assert/strict'
import test from 'node:test'
import { all, output } from '@pulumi/pulumi'
import { awsApiProvider } from '../stack/providers/aws/api.ts'

test('AWS worker overrides the inherited warm floor and warmup and stays a single instance', () => {
  const globals = globalThis as any
  const previous = { aws: globals.aws, sst: globals.sst, $app: globals.$app, $util: globals.$util }
  const resources = new Map<string, any>()
  class Resource {
    arn = output('generated-arn')
    name = output('resource-name')
    constructor(name: string, args: any) {
      resources.set(name, args)
    }
  }
  class Service {
    url = output('https://api.example.com/')
    nodes = {
      loadBalancer: {
        arn: output('arn:aws:elasticloadbalancing:us-west-2:123456789012:loadbalancer/app/actual-api/123'),
        arnSuffix: output('app/actual-api/123'),
      },
      taskRole: { arn: output('task-role-arn'), name: output('task-role') },
    }
    constructor(name: string, args: any) {
      resources.set(name, args)
    }
  }
  class Router {
    url = output('https://dashboard.example.com/')
    route() {}
  }
  try {
    globals.$app = { stage: 'dev' }
    globals.$util = { all, output }
    globals.aws = {
      wafv2: { WebAcl: Resource, WebAclAssociation: Resource },
      iam: { Role: Resource, RolePolicy: Resource },
    }
    globals.sst = { aws: { Service, Router } }
    awsApiProvider({
      domain: 'example.com',
      dashboardDomain: null,
      dns: {} as any,
      dependencies: {
        host: { cloud: 'aws', cluster: {} },
        placement: { cloud: 'aws' },
        storage: {
          binding: { cloud: 'aws', bucketArn: output('bucket-arn'), credentialVending: { roleName: 'vending' } },
        },
        database: { binding: { passwordRef: output('db-password') } },
        cache: { binding: { passwordRef: output('cache-password') } },
        clickhouse: { active: false },
        waitFor: [],
      } as any,
    })({
      domain: 'example.com',
      image: 'api-image',
      port: 3000,
      environment: {
        CLOUD_APP_PROCESS_ROLE: 'api',
        // What a sized stage sets for the API's warm floor and aggressive
        // warmup; the worker must override both, not inherit them.
        DB_POOL_MIN: '20',
        DB_POOL_AGGRESSIVE_WARMUP_ENABLED: 'true',
      },
      secrets: {},
      capabilities: [],
    })

    const api = resources.get('Api')
    const worker = resources.get('CloudAppWorker')
    assert.ok(api, 'the API service must be provisioned')
    assert.ok(worker, 'the worker service must be provisioned')
    assert.equal(api.environment.DB_POOL_MIN, '20')
    assert.equal(api.environment.DB_POOL_AGGRESSIVE_WARMUP_ENABLED, 'true')
    assert.equal(worker.environment.DB_POOL_MIN, '0')
    assert.equal(worker.environment.DB_POOL_AGGRESSIVE_WARMUP_ENABLED, 'false')
    assert.equal(worker.environment.CLOUD_APP_PROCESS_ROLE, 'worker')
    assert.equal(worker.environment.API_CLUSTER_WORKERS, '0')
    assert.deepEqual(worker.scaling, { min: 1, max: 1 })
  } finally {
    Object.assign(globals, previous)
  }
})
