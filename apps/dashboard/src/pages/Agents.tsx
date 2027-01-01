// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { generatePath, Link } from 'react-router-dom'
import { AgentPrompt } from '@/components/agents/AgentPrompt'
import { MacCodex } from '@/components/agents/MacCodex'
import { ago, harness, problem, STATUS, STATUS_ORDER } from '@/components/agents/catalog'
import { badgeVariants } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ChevronRight, KeyRound } from '@/components/ui/icon'
import { Skeleton } from '@/components/ui/skeleton'
import { RoutePath } from '@/enums/RoutePath'
import { useAgentList, type ListedAgent } from '@/hooks/useAgents'
import { usePageTitle } from '@/hooks/usePageTitle'
import { cn } from '@/lib/utils'

function AgentRow({ agent }: { agent: ListedAgent }) {
  const { Mark, name } = harness(agent.provider)
  const terminal = agent.agent_id === 'terminal'
  return (
    <li>
      <Link
        to={generatePath(RoutePath.AGENT_DETAILS, { boxId: agent.box_id, agentId: agent.agent_id })}
        className="group flex items-center gap-3 p-3 hover:bg-control-hover focus-visible:-outline-offset-4 sm:p-4"
      >
        <span className="agent-mark">
          <Mark aria-hidden className="size-5" />
        </span>
        <span className="flex min-w-0 flex-1 flex-col items-start gap-1.5 sm:flex-row sm:items-center sm:gap-4">
          <span className="grid w-full min-w-0 gap-0.5 sm:flex-1">
            <span className="truncate text-body font-semibold" title={agent.title ?? undefined}>
              {agent.title || (terminal ? name : 'Untitled agent')}
            </span>
            <span className="text-meta text-muted-foreground [overflow-wrap:anywhere]">
              {[terminal ? agent.box_name : name, agent.repository, agent.box_state === 'started' ? '' : 'Box asleep']
                .filter(Boolean)
                .join(' · ')}
            </span>
          </span>
          <span className="flex flex-wrap items-center gap-x-3 gap-y-1">
            {agent.need && <span className={badgeVariants({ variant: 'warning' })}>{agent.need}</span>}
            <time dateTime={agent.updated_at} className="text-meta tabular-nums text-muted-foreground">
              {ago(agent.updated_at)}
            </time>
          </span>
        </span>
        <ChevronRight aria-hidden className="size-4 shrink-0 text-muted-foreground group-hover:text-primary" />
      </Link>
    </li>
  )
}

function AgentList() {
  const { agents, error, retry } = useAgentList()
  if (error && !agents)
    return (
      <div role="alert" className="flex flex-wrap items-center gap-3 text-body">
        <p className="text-destructive-foreground">{problem(error)}</p>
        <Button size="sm" variant="outline" onClick={() => retry()}>
          Try again
        </Button>
      </div>
    )
  if (!agents)
    return (
      <div role="status" aria-label="Loading agents" className="grid gap-2">
        <Skeleton className="h-14" />
        <Skeleton className="h-14" />
      </div>
    )
  return STATUS_ORDER.map((status) => {
    const rows = agents.filter((agent) => agent.status === status)
    if (!rows.length) return null
    return (
      <section key={status} aria-labelledby={'agents-' + status}>
        <h2 id={'agents-' + status} className="agent-group-title">
          <span aria-hidden className={cn('size-2 rounded-full', STATUS[status].dot)} />
          {STATUS[status].name}
          <span className="rounded-control bg-muted px-1.5 text-meta tabular-nums text-muted-foreground">
            {rows.length}
          </span>
        </h2>
        <ul className="agent-list">
          {rows.map((agent) => (
            <AgentRow key={agent.box_id + agent.agent_id} agent={agent} />
          ))}
        </ul>
      </section>
    )
  })
}

export default function Agents() {
  usePageTitle('Agents')
  return (
    <main className="agent-page">
      <header className="resource-page-header">
        <h1 className="resource-title">Agents</h1>
        <MacCodex target="running" />
        <Button asChild variant="outline" size="sm">
          <Link to={RoutePath.AGENT_ACCOUNTS}>
            <KeyRound aria-hidden />
            Agent accounts
          </Link>
        </Button>
      </header>
      <AgentPrompt />
      <div className="mt-8 grid grid-cols-1 gap-6">
        <AgentList />
      </div>
    </main>
  )
}
