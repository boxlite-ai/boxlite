import { setTimeout } from 'node:timers/promises'
import type { RunCommand } from './upgrade-runners.ts'

type Service = {
  status: string
  serviceName: string
  taskDefinition: string
  desiredCount: number
  runningCount: number
  pendingCount: number
  deployments: Array<{ status: string; taskDefinition: string; rolloutState?: string }>
  loadBalancers: Array<{ containerName: string; targetGroupArn: string }>
}

type Task = {
  taskArn: string
  taskDefinitionArn: string
  lastStatus: string
  attachments?: Array<{ details?: Array<{ name: string; value: string }> }>
}

export async function verifyAwsProxyRollout({
  app,
  stage,
  region,
  tag,
  run,
  clock = Date.now,
  sleep = setTimeout,
}: {
  app: string
  stage: string
  region: string
  tag: string
  run: RunCommand
  clock?: () => number
  sleep?: (ms: number) => Promise<void>
}) {
  function read<T>(args: string[]): T {
    const response = run('aws', [...args, '--region', region, '--output', 'json', '--no-cli-pager'])
    if (!response.ok) throw new Error(`Could not read AWS rollout evidence via ${args.slice(0, 2).join(' ')}`)
    return JSON.parse(response.stdout) as T
  }

  const tagged = read<{ ResourceTagMappingList: Array<{ ResourceARN: string }> }>([
    'resourcegroupstaggingapi',
    'get-resources',
    '--resource-type-filters',
    'ecs:cluster',
    '--tag-filters',
    `Key=sst:app,Values=${app}`,
    `Key=sst:stage,Values=${stage}`,
  ])
  if (tagged.ResourceTagMappingList?.length !== 1) throw new Error('Could not identify one ECS cluster for the stage')
  const cluster = tagged.ResourceTagMappingList[0].ResourceARN
  const describeService = () =>
    read<{ services: Service[]; failures?: unknown[] }>([
      'ecs',
      'describe-services',
      '--cluster',
      cluster,
      '--services',
      'Api',
    ])
  const deadline = clock() + 300_000

  while (clock() < deadline) {
    const { services, failures } = describeService()
    if (failures?.length || services?.length !== 1) throw new Error('Could not identify the stage API ECS service')
    const [service] = services
    if (
      service.status === 'ACTIVE' &&
      service.desiredCount > 0 &&
      service.runningCount === service.desiredCount &&
      service.pendingCount === 0 &&
      service.deployments?.length === 1 &&
      service.deployments[0].status === 'PRIMARY' &&
      service.deployments[0].taskDefinition === service.taskDefinition &&
      service.deployments[0].rolloutState === 'COMPLETED'
    ) {
      const target = service.loadBalancers?.find(({ containerName }) => containerName === 'Api')
      const definition = read<{ taskDefinition: { containerDefinitions: Array<{ name: string; image: string }> } }>([
        'ecs',
        'describe-task-definition',
        '--task-definition',
        service.taskDefinition,
      ])
      const image = definition.taskDefinition.containerDefinitions.find(({ name }) => name === 'Api')?.image
      if (!image?.endsWith(`:${tag}`) || !target?.targetGroupArn) {
        throw new Error('The AWS proxy rollout differs from the selected API artifact or target group')
      }

      const list = (status: 'RUNNING' | 'STOPPED') =>
        read<{ taskArns: string[] }>([
          'ecs',
          'list-tasks',
          '--cluster',
          cluster,
          '--service-name',
          service.serviceName,
          '--desired-status',
          status,
        ]).taskArns
      const running = list('RUNNING')
      const stopping = list('STOPPED')
      const arns = [...new Set([...running, ...stopping])]
      const tasks: Task[] = []
      for (let offset = 0; offset < arns.length; offset += 100) {
        const response = read<{ tasks: Task[]; failures?: unknown[] }>([
          'ecs',
          'describe-tasks',
          '--cluster',
          cluster,
          '--tasks',
          ...arns.slice(offset, offset + 100),
        ])
        if (response.failures?.length) throw new Error('AWS returned incomplete API task evidence')
        tasks.push(...response.tasks)
      }

      const active = tasks.filter(({ taskArn }) => running.includes(taskArn))
      const addresses = new Set(
        active.flatMap(({ attachments }) =>
          (attachments ?? []).flatMap(({ details }) =>
            (details ?? []).filter(({ name }) => name === 'privateIPv4Address').map(({ value }) => value),
          ),
        ),
      )
      const { TargetHealthDescriptions: targets } = read<{
        TargetHealthDescriptions: Array<{ Target: { Id: string }; TargetHealth: { State: string } }>
      }>(['elbv2', 'describe-target-health', '--target-group-arn', target.targetGroupArn])
      if (
        tasks.length === arns.length &&
        active.length === service.desiredCount &&
        active.every((task) => task.lastStatus === 'RUNNING' && task.taskDefinitionArn === service.taskDefinition) &&
        tasks.filter(({ taskArn }) => stopping.includes(taskArn)).every(({ lastStatus }) => lastStatus === 'STOPPED') &&
        addresses.size === service.desiredCount &&
        targets?.length === addresses.size &&
        new Set(targets.map(({ Target }) => Target.Id)).size === addresses.size &&
        targets.every(({ Target, TargetHealth }) => addresses.has(Target.Id) && TargetHealth.State === 'healthy')
      ) {
        const latest = describeService()
        if (
          !latest.failures?.length &&
          latest.services?.length === 1 &&
          latest.services[0].taskDefinition === service.taskDefinition &&
          latest.services[0].deployments?.length === 1 &&
          latest.services[0].runningCount === service.desiredCount
        )
          return
      }
    }
    await sleep(5_000)
  }
  throw new Error('Prior AWS API tasks or targets have not retired')
}
