// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useMemo, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  joinEarlier,
  joinNewest,
  latestTurn,
  readEarlier,
  readNewest,
  type History,
  type ReadPage,
} from '@/api/agent-history'
import { followText, NOTHING_LIVE } from '@/api/agent-live'
import {
  agentsApi,
  agentStatus,
  isBusy,
  isClaudeChat,
  readAgentEvents,
  type AgentAccount,
  type AgentEntry,
  type AgentModels,
  type AgentNow,
  type AgentsApi,
  type SendOptions,
} from '@/api/agents'
import { BoxliteError } from '@/api/errors'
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
  models: (org: string, id: string) => ['agent-models', org, id] as const,
  /** What a new agent was asked, shown until its saved conversation is read. */
  task: (org: string, id: string) => ['agent-task', org, id] as const,
}

type Statuses = Record<string, AgentNow>
/** Reads each running agent's status, four at a time. An agent whose read fails keeps its last known status. */
async function readStatuses(api: AgentsApi, entries: AgentEntry[], signal: AbortSignal, last: Statuses = {}) {
  const found: Statuses = {}
  const todo = entries.filter((entry) => entry.box_state === 'started' && entry.agent_id !== 'terminal')
  await Promise.all(
    Array.from({ length: 4 }, async () => {
      for (let entry = todo.shift(); entry && !signal.aborted; entry = todo.shift()) {
        const now = await api.now(entry, signal).catch(() => last[entry.agent_id])
        if (now) found[entry.agent_id] = now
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
            // Terminal agents have no chat status endpoint to query.
            ...(entry.agent_id === 'terminal'
              ? { status: 'idle' as const, need: undefined }
              : agentStatus(entry.box_state, statuses.data?.[entry.agent_id])),
          })),
    [entries, statuses.data, statuses.isLoading],
  )
  return { agents, readAt: list.dataUpdatedAt, error: list.error, retry: list.refetch }
}
export type ListedAgent = NonNullable<ReturnType<typeof useAgentList>['agents']>[number]

/** An agent with a named key can change payer without changing Box or agent ID. */
export function useSessionKey(agent: ListedAgent) {
  const { api, org } = useAgentsApi()
  return useQuery({
    queryKey: ['agent-session-key', org, agent.box_id],
    queryFn: ({ signal }) => api.sessionKey(agent.box_id, signal),
    enabled: !!org && (!!agent.account || isClaudeChat(agent)) && !agent.key_revoked,
    refetchInterval: ({ state }) => (state.data === null || state.data?.status === 'revoked' ? false : 5000),
  })
}

/** Fails for an agent in a Box from before models could be listed, which then offers no choice. */
export function useAgentModels({ box_id, agent_id, box_state }: ListedAgent) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const queryKey = agentKeys.models(org, agent_id)
  const { data, refetch } = useQuery({
    queryKey,
    queryFn: ({ signal }) => api.models(box_id, agent_id, signal),
    enabled: !!org && box_state === 'started',
    refetchOnMount: 'always',
    retry: false,
  })
  /** What the person picked for the next message. */
  const [choice, choose] = useState<SendOptions>()
  /** Sends a message with the choice, which then is what the agent uses. */
  const apply = async (send: (options?: SendOptions) => Promise<void>) => {
    if (!choice) return send()
    // A read that began before would bring back the old model.
    await cache.cancelQueries({ queryKey })
    choose(undefined)
    cache.setQueryData<AgentModels>(queryKey, (held) => held && { ...held, current: choice })
    try {
      await send(choice)
    } catch (error) {
      choose(choice)
      throw error
    } finally {
      // The agent fills in what the choice left open. It can also have changed its model before it failed.
      void refetch()
    }
  }
  return { data, refetch, choice, choose, apply }
}

export function useAgentAccounts(poll?: number) {
  const { api, org } = useAgentsApi()
  const accounts = useQuery({
    queryKey: agentKeys.accounts(org),
    queryFn: ({ signal }) => api.accounts(signal),
    // A stale shared subscription can be removed, but never tested, replaced or selected.
    select: (data) => ({
      ...data,
      items: data.items.map((account): AgentAccount => {
        if (account.scope !== 'organization') return account
        if (account.provider === 'opencode-go')
          return { ...account, status: 'unavailable', models: {}, message: 'OpenCode Go keys are personal.' }
        if (account.provider === 'claude-plan' && data.claude_personal_only)
          return {
            ...account,
            status: 'unavailable',
            models: {},
            message: 'This organization requires personal plans.',
          }
        return account
      }),
    }),
    enabled: !!org,
    refetchInterval: poll,
  })
  // Restore a plan's priority at its reset even if the picker stays open.
  const now = Date.now()
  const next = accounts.data?.items.reduce((first, item) => {
    const reset = item.limited_until && Date.parse(item.limited_until)
    return reset && reset > now ? Math.min(first, reset) : first
  }, Infinity)
  const [, updateClock] = useState(0)
  useEffect(() => {
    if (!next || !Number.isFinite(next)) return
    const timer = setTimeout(() => updateClock((tick) => tick + 1), next - Date.now())
    return () => clearTimeout(timer)
  }, [next])
  return accounts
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
  const historyKey = useMemo(() => [...key, 'history'], [key])
  const enabled = awake && !!agentId && !!org
  const state = useQuery({
    queryKey: [...key, 'state'],
    queryFn: ({ signal }) => api.state(boxId, agentId, signal),
    enabled,
    refetchInterval: 5000,
  })
  /** What the agent does, once enough is read to tell. */
  const nowWith = (held?: History): AgentNow | undefined =>
    state.data && (held || (isBusy(state.data) && !state.data.resting))
      ? { state: state.data, latest: held && latestTurn(held) }
      : undefined
  const isWorking = (now?: AgentNow) => agentStatus(awake ? 'started' : 'stopped', now).status === 'working'
  const history = useQuery({
    queryKey: historyKey,
    queryFn: async ({ signal }) => {
      const fresh = await readNewest(api.items(boxId, agentId, signal), cache.getQueryData<History>(historyKey))
      // Earlier messages can have arrived meanwhile, so join with what is held now.
      return joinNewest(cache.getQueryData<History>(historyKey), fresh)
    },
    enabled,
    // Codex sends no event when a command or an edit finishes.
    refetchInterval: (query) => isWorking(nowWith(query.state.data)) && 2000,
  })
  const now = nowWith(history.data)
  const latest = history.data && latestTurn(history.data)
  const active = isWorking(now)
  const current = latest?.id ?? ''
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
  // Until both reads have an answer, nobody can tell that the reply has begun and ended.
  const listening = enabled && (active || sentAfter === current || (sentAfter !== undefined && !now))
  const earlier = useMutation({
    mutationFn: async () => {
      const read: ReadPage = api.items(boxId, agentId)
      const token = cache.getQueryData<History>(historyKey)?.next
      if (!token) return
      try {
        const found = await readEarlier(read, token)
        cache.setQueryData<History>(historyKey, (held) => held && joinEarlier(held, token, found))
      } catch (error) {
        // The agent no longer has the place where that read would begin, so what is shown is out of date.
        if (!(error instanceof BoxliteError && error.statusCode === 400)) throw error
        cache.setQueryData<History>(historyKey, await readNewest(read))
      }
    },
  })
  // Read the result once more when a turn ends, because its last items are saved late.
  useEffect(() => {
    if (enabled) void cache.invalidateQueries({ queryKey: historyKey })
  }, [active, enabled, cache, historyKey])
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
            if (event.agent_id === agentId && event.kind === 'claude.handoff')
              void cache.invalidateQueries({ queryKey: ['agent-session-key', org, boxId] })
            const next = followText(text, event, agentId)
            // Text still being written is not in the history yet, so it is no reason to read it.
            if (next === text || !next.texts.length) refresh()
            text = next
            setLive(next)
          })
        } catch {
          // The timed reads cover the gap until the next attempt.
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
  }, [api, org, boxId, agentId, listening, cache, key])
  const refresh = () => cache.invalidateQueries({ queryKey: key })
  return { history, earlier, state, now, latest, live: texts, expectReply, expectNoReply, refresh }
}
