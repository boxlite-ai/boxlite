// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useMemo, useRef, useState } from 'react'
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query'
import { followText, NOTHING_LIVE } from '@/api/agent-live'
import { agentsApi, agentStatus, readAgentEvents, type AgentEntry, type AgentTurn, type AgentsApi } from '@/api/agents'
import { useApi } from './useApi'
import { useSelectedOrganization } from './useSelectedOrganization'

export function useAgentsApi(): { api: AgentsApi; org: string } {
  const { axiosInstance } = useApi()
  const org = useSelectedOrganization().selectedOrganization?.id ?? ''
  return { api: useMemo(() => agentsApi(axiosInstance, org), [axiosInstance, org]), org }
}

export const agentKeys = {
  list: (org: string) => ['agents', org] as const,
  statuses: (org: string) => ['agent-statuses', org] as const,
  accounts: (org: string) => ['agent-accounts', org] as const,
  conversation: (org: string, id: string) => ['agent', org, id] as const,
  /** What a new agent was asked, shown until its saved conversation is read. */
  task: (org: string, id: string) => ['agent-task', org, id] as const,
}

type Statuses = Record<string, AgentTurn>
/** Reads each running agent's status, four at a time. An agent whose read fails keeps its last known status. */
async function readStatuses(api: AgentsApi, entries: AgentEntry[], signal: AbortSignal, last: Statuses = {}) {
  const found: Statuses = {}
  const todo = entries.filter((entry) => entry.box_state === 'started')
  await Promise.all(
    Array.from({ length: 4 }, async () => {
      for (let entry = todo.shift(); entry && !signal.aborted; entry = todo.shift()) {
        const turn = await api.status(entry, signal).catch(() => last[entry.agent_id])
        if (turn) found[entry.agent_id] = turn
      }
    }),
  )
  return found
}

export function useAgentList(enabled = true) {
  const { api, org } = useAgentsApi()
  const list = useQuery({
    queryKey: agentKeys.list(org),
    queryFn: ({ signal }) => api.list(signal),
    enabled: enabled && !!org,
    refetchInterval: 8000,
    refetchOnMount: 'always',
  })
  const entries = list.data
  const lastStatuses = useRef<Statuses>(undefined)
  const statuses = useQuery({
    queryKey: [...agentKeys.statuses(org), entries?.map((e) => [e.agent_id, e.turn_id, e.box_state])],
    queryFn: ({ signal }) => readStatuses(api, entries ?? [], signal, lastStatuses.current),
    enabled: !!entries?.length,
    refetchInterval: 8000,
    placeholderData: (previous) => previous,
  })
  lastStatuses.current = statuses.data
  const agents = useMemo(
    () =>
      statuses.isLoading
        ? undefined
        : entries?.map((entry) => ({
            ...entry,
            ...agentStatus(entry.box_state, statuses.data?.[entry.agent_id]),
          })),
    [entries, statuses.data, statuses.isLoading],
  )
  return { agents, readAt: list.dataUpdatedAt, error: list.error, retry: list.refetch }
}
export type ListedAgent = NonNullable<ReturnType<typeof useAgentList>['agents']>[number]

export function useAgentAccounts(poll?: number) {
  const { api, org } = useAgentsApi()
  return useQuery({
    queryKey: agentKeys.accounts(org),
    queryFn: ({ signal }) => api.accounts(signal),
    enabled: !!org,
    refetchInterval: poll,
  })
}

/**
 * The saved history says what the conversation is. The event stream says when to read it again, and
 * carries the text the agent is still writing. An open stream keeps the Box from stopping by
 * itself, so it is open only while the agent works. The other reads do not count as activity.
 */
export function useConversation(boxId: string, agentId: string, awake: boolean, isNew: boolean) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const key = useMemo(() => agentKeys.conversation(org, agentId), [org, agentId])
  const enabled = awake && !!agentId && !!org
  const turn = useQuery({
    queryKey: [...key, 'status'],
    queryFn: ({ signal }) => api.status({ box_id: boxId, agent_id: agentId }, signal),
    enabled,
    refetchInterval: 5000,
  })
  const active = agentStatus(awake ? 'started' : 'stopped', turn.data).status === 'working'
  const current = turn.data?.id ?? ''
  /** The turn that was the latest when this page sent a message, so the next one has yet to begin. */
  const [sentAfter, setTurnBefore] = useState(isNew ? '' : undefined)
  /** Only the first connection after a message is open before its reply begins. */
  const opensBeforeReply = useRef(isNew)
  const [live, setLive] = useState(NOTHING_LIVE)
  /** What a turn wrote before a message that failed. Codex does not save a stopped reply, so this can be its only copy. */
  const [kept, setKept] = useState({ turn: '', texts: NOTHING_LIVE.texts })
  const texts = live.texts.length || kept.turn !== current ? live.texts : kept.texts
  /** Call before a message is sent to an agent that is not working. */
  const expectReply = () => {
    // Text of the turn before must not look like the reply to the new message.
    setLive(NOTHING_LIVE)
    setKept({ turn: '', texts: [] })
    opensBeforeReply.current = true
    setTurnBefore(current)
  }
  /**
   * Call when that message could not be sent, from the render that sent it: its text is the text of
   * the turn before. The agent can have begun a reply all the same, and then that reply shows.
   */
  const expectNoReply = () => {
    opensBeforeReply.current = false
    setTurnBefore(undefined)
    setKept({ turn: current, texts })
  }
  const listening = enabled && (active || sentAfter === current)
  const history = useInfiniteQuery({
    queryKey: [...key, 'history'],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam, signal }) => api.history(boxId, agentId, pageParam, signal),
    getNextPageParam: (page) => page.next_page_token || undefined,
    enabled,
    // Codex sends no event when a command or an edit finishes.
    refetchInterval: active && 2000,
  })
  // Read the result once more when a turn ends, because its last items are saved late.
  useEffect(() => {
    if (enabled) void cache.invalidateQueries({ queryKey: [...key, 'history'] })
  }, [active, enabled, cache, key])
  useEffect(() => {
    if (!listening) return
    const stop = new AbortController()
    let timer: ReturnType<typeof setTimeout> | undefined
    let reading = false
    let again = false
    // Events can arrive faster than a read finishes. Let a read that has begun complete, then read
    // once more, because it can miss what the later events reported.
    const refresh = () => {
      if (reading) again = true
      else timer ??= setTimeout(read, 300)
    }
    const read = async () => {
      timer = undefined
      reading = true
      again = cache.isFetching({ queryKey: key }) > 0
      await cache.invalidateQueries({ queryKey: key }, { cancelRefetch: false })
      reading = false
      if (again && !stop.signal.aborted) refresh()
    }
    void (async () => {
      while (!stop.signal.aborted) {
        try {
          const events = await api.events(boxId, agentId, stop.signal)
          let text = { ...NOTHING_LIVE, whole: opensBeforeReply.current }
          opensBeforeReply.current = false
          setLive(text)
          await readAgentEvents(events, (event) => {
            const next = followText(text, event, agentId)
            // Text still being written is not in the history yet, so it is no reason to read it.
            if (next === text || !next.texts.length) refresh()
            text = next
            setLive(next)
          })
        } catch {
          // The timed status read covers the gap until the next attempt.
        }
        await new Promise((resolve) => setTimeout(resolve, 2000))
      }
    })()
    return () => {
      stop.abort()
      clearTimeout(timer)
      // The agent can save its last items a moment after it says it is done.
      setTimeout(() => void cache.invalidateQueries({ queryKey: key }), 1500)
    }
  }, [api, boxId, agentId, listening, cache, key])
  const refresh = () => cache.invalidateQueries({ queryKey: key })
  return { history, turn, live: texts, expectReply, expectNoReply, refresh }
}
