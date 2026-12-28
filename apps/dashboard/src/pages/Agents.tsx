// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { generatePath, Link } from 'react-router-dom'
import { AgentPrompt } from '@/components/agents/AgentPrompt'
import { ago, harness, problem, STATUS, STATUS_ORDER } from '@/components/agents/catalog'
import { Button } from '@/components/ui/button'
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
        className="flex items-center gap-3 px-4 py-3 hover:bg-control-hover focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
      >
        <Mark aria-hidden className="size-4 shrink-0 text-muted-foreground" />
        <span className="min-w-0 flex-1">
          <span className="block truncate text-body font-semibold">
            {agent.title || (terminal ? name : 'Untitled agent')}
          </span>
          <span className="block truncate text-meta text-muted-foreground">
            {[terminal ? agent.box_name : name, agent.repository, agent.box_state === 'started' ? '' : 'Box asleep']
              .filter(Boolean)
              .join(' · ')}
          </span>
        </span>
        {agent.need && <span className="shrink-0 text-meta text-warning-foreground">{agent.need}</span>}
        <time dateTime={agent.updated_at} className="hidden shrink-0 text-meta text-muted-foreground sm:block">
          {ago(agent.updated_at)}
        </time>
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
        <h2 id={'agents-' + status} className="mb-2 flex items-center gap-2 text-body font-semibold">
          <span className={cn('size-2 rounded-full', STATUS[status].dot)} />
          {STATUS[status].name}
          <span className="font-normal tabular-nums text-muted-foreground">{rows.length}</span>
        </h2>
        <ul className="divide-y divide-border overflow-hidden rounded-surface border border-border">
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
    <main className="mx-auto w-full max-w-3xl px-4 py-10 sm:py-16">
      <h1 className="mb-6 font-display text-page font-semibold">What should your agent work on?</h1>
      <AgentPrompt />
      <div className="mt-10 grid grid-cols-1 gap-8">
        <AgentList />
      </div>
    </main>
  )
}
