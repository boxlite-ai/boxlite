// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { replaceEqualDeep, useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { generatePath, Link, useLocation, useNavigate, useParams } from 'react-router-dom'
import { readNewest, type History } from '@/api/agent-history'
import {
  agentStatus,
  isClaudeChat,
  isUnanswered,
  type AgentStatus,
  type AgentTurn,
  type SendOptions,
  type SessionKey,
} from '@/api/agents'
import { BoxliteError } from '@/api/errors'
import { Responding } from '@/components/agents/AgentBlocks'
import { AgentChat, type ChatActions } from '@/components/agents/AgentChat'
import { AgentPreview } from '@/components/agents/AgentPreview'
import type { Upload } from '@/components/agents/files'
import { harness, payer, PHASES, problem, provider, STATUS, usageText } from '@/components/agents/catalog'
import { ModelSettings } from '@/components/agents/ModelSettings'
import { ConnectAccountDialog } from '@/components/agents/ConnectAccountDialog'
import {
  errorMessage,
  hasArrived,
  saidIds,
  toMessages,
  toQueue,
  userMessage,
  withLive,
  type Sending,
} from '@/components/agents/messages'
import { BoxTerminal } from '@/components/boxes/BoxTerminal'
import { Button } from '@/components/ui/button'
import { ArrowLeft, Container, MessageCircle, Monitor, SquareTerminal } from '@/components/ui/icon'
import { Skeleton } from '@/components/ui/skeleton'
import { RoutePath } from '@/enums/RoutePath'
import {
  agentKeys,
  useAgentAccounts,
  useAgentList,
  useAgentModels,
  useAgentsApi,
  useConversation,
  useSessionKey,
  type ListedAgent,
} from '@/hooks/useAgents'
import { usePageTitle } from '@/hooks/usePageTitle'

const VIEWS = ['Chat', 'Terminal', 'Preview'] as const
type View = (typeof VIEWS)[number]
const VIEW_ICONS = { Chat: MessageCircle, Terminal: SquareTerminal, Preview: Monitor }

function Frame({
  title,
  status,
  about,
  children,
  right,
}: {
  title: string
  status?: AgentStatus
  about?: (string | null | undefined)[]
  right?: ReactNode
  children: ReactNode
}) {
  usePageTitle(title)
  const details = about?.filter(Boolean).join(' · ')
  return (
    <main className="flex h-[var(--app-content-height)] min-h-0 flex-col [overflow-wrap:anywhere]">
      <header className="flex flex-wrap items-center gap-x-3 gap-y-2 border-b border-border bg-card px-3 py-2.5 sm:px-4">
        <Button asChild variant="quiet" size="icon-sm">
          <Link to={RoutePath.AGENTS} aria-label="Back to agents">
            <ArrowLeft />
          </Link>
        </Button>
        <div className="grid min-w-0 flex-1 basis-52 grid-cols-1 gap-0.5">
          <h1 className="truncate text-em font-semibold" title={title}>
            {title}
          </h1>
          {status && (
            <p className="flex items-center gap-2 text-meta text-muted-foreground">
              <span className="resource-status">
                <span aria-hidden className={STATUS[status].dot} />
                {STATUS[status].name}
              </span>
              {details && (
                <span className="truncate border-l border-border pl-2" title={details}>
                  {details}
                </span>
              )}
            </p>
          )}
        </div>
        {right}
      </header>
      {children}
    </main>
  )
}

const idleActions: ChatActions = {
  send: async () => {},
  steer: async () => {},
  promote: () => {},
  remove: async () => false,
  stop: async () => {},
}

function StartingAgent({ id }: { id: string }) {
  const { api, org } = useAgentsApi()
  const { state } = useLocation()
  const { data, error } = useQuery({
    queryKey: ['agent-start', org, id],
    queryFn: ({ signal }) => api.starting(id, signal),
    enabled: !!org,
    // A read that failed may work later, but there is no hurry.
    refetchInterval: ({ state }) =>
      state.data?.error || state.data?.phase === 'done' ? false : state.error ? 5000 : 800,
  })
  const cache = useQueryClient()
  const navigate = useNavigate()
  useEffect(() => {
    if (data?.phase !== 'done' || !data.box_id || !data.agent_id) return
    if (data.agent_id !== 'terminal') cache.setQueryData(agentKeys.task(org, data.agent_id), data.task)
    navigate(generatePath(RoutePath.AGENT_DETAILS, { boxId: data.box_id, agentId: data.agent_id }), { replace: true })
  }, [data, cache, navigate, org])
  const failure = data?.error ?? (error && problem(error))
  return (
    <Frame
      title={data?.task.split('\n')[0] || 'New agent'}
      status={failure ? 'failed' : 'working'}
      about={[data && harness(data.agent).name]}
    >
      <AgentChat
        messages={[
          ...(data?.task ? [userMessage('task', data.task)] : []),
          ...(failure ? [errorMessage('failure', failure)] : []),
        ]}
        queue={[]}
        working={!failure}
        progress={failure ? undefined : PHASES[data?.phase ?? 'box']}
        actions={idleActions}
        readOnly
        notice={
          failure && (
            <Button asChild variant="outline">
              <Link to={RoutePath.AGENTS} state={state}>
                Edit and try again
              </Link>
            </Button>
          )
        }
      />
    </Frame>
  )
}

/** Keeps the parts of a value that did not change, so only the messages that did are drawn again. */
function useUnchanged<T>(value: T): T {
  const kept = useRef(value)
  kept.current = replaceEqualDeep(kept.current, value)
  return kept.current
}

const NOTHING_READ: History = { items: [], turns: [], next: null }
/** Codex cannot name the active turn of an old conversation, but its items can. */
const unendedId = (turn?: AgentTurn) => (turn && ['running', 'unknown'].includes(turn.status) ? turn.id : undefined)

function Pane({ open, children }: { open: boolean; children: ReactNode }) {
  return <div className={open ? 'flex min-h-0 flex-1 flex-col' : 'hidden'}>{children}</div>
}

/** Switches between the views of an agent, and links to its Box. */
function Views({
  agent,
  views,
  view,
  show,
}: {
  agent: ListedAgent
  views: readonly View[]
  view: View
  show: (view: View) => void
}) {
  return (
    <div className="flex w-full min-w-0 items-center justify-between gap-2 sm:w-auto">
      <div role="group" aria-label="View" className="flex rounded-control border border-border bg-background p-0.5">
        {views.map((item) => {
          const Icon = VIEW_ICONS[item]
          return (
            <Button
              key={item}
              size="sm"
              variant="quiet"
              className="px-2 focus-visible:z-10 sm:px-3"
              aria-pressed={item === view}
              onClick={() => show(item)}
            >
              <Icon aria-hidden className="hidden xs:block" />
              {item}
            </Button>
          )
        })}
      </div>
      <Button asChild size="sm" variant="quiet" className="min-w-0 shrink px-1.5 sm:px-2.5">
        <Link
          to={generatePath(RoutePath.BOX_DETAILS, { boxId: agent.box_id })}
          aria-label={`Open Box ${agent.box_name}`}
          title={agent.box_name}
          className="max-w-48"
        >
          <Container />
          <span className="truncate">{agent.box_name}</span>
        </Link>
      </Button>
    </div>
  )
}

/** Shows the program, and starts it when it does not run. The program runs on when nobody looks. */
const OPEN_PROGRAM = 'exec sh /home/boxlite/.boxlite-agent/open'

function KeyNotice({ info, plan, children }: { info: SessionKey; plan?: boolean; children?: ReactNode }) {
  const reset = info.reset_at ?? info.usage?.reset_at
  const time = reset && new Date(reset).toLocaleString()
  return (
    <div role="status" className="flex-none rounded-control bg-muted px-3 py-2 text-meta [overflow-wrap:anywhere]">
      {info.switched ? 'Switched to ' : 'Using '}
      {info.fallback_agent && (
        <>
          {harness(info.fallback_agent).name} · {info.model} ·{' '}
        </>
      )}
      {payer(info)}. {info.status === 'active' && (usageText(info.usage, info.usage_at) || (plan && 'Usage unknown.'))}
      {info.status === 'quota' && plan && (time ? `Limit reached. Resets ${time}.` : 'Quota reached.')}
      {info.status === 'quota' &&
        !plan &&
        (time ? `Quota reached. Continue here after ${time}.` : 'Quota reached. Continue here when the quota resets.')}
      {plan &&
        info.status === 'quota' &&
        info.usage &&
        ' ' + usageText({ ...info.usage, reset_at: undefined }, info.usage_at)}
      {info.status === 'expired' &&
        (info.fallback_agent ? (
          <>
            Reconnect this account in{' '}
            <Link className="underline focus-visible:outline-ring" to={RoutePath.AGENT_ACCOUNTS}>
              Agent accounts
            </Link>
            .
          </>
        ) : plan ? (
          <>
            Sign-in expired. The owner can renew this plan in{' '}
            <Link className="underline focus-visible:outline-ring" to={RoutePath.AGENT_ACCOUNTS}>
              Agent accounts
            </Link>
            .
          </>
        ) : (
          <>
            Key rejected. {info.scope === 'organization' && 'The organization owner can '}
            <Link className="underline focus-visible:outline-ring" to={RoutePath.AGENT_ACCOUNTS}>
              {info.scope === 'organization' ? 'replace the key' : 'Replace the key'}
            </Link>{' '}
            to continue.
          </>
        ))}
      {info.status === 'revoked' && 'Key revoked. Start a new agent.'}
      {children}
    </div>
  )
}

function TerminalAgent({ agent }: { agent: ListedAgent }) {
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const { name } = harness(agent.provider)
  const session = useSessionKey(agent)
  const [view, setView] = useState<View>('Terminal')
  const wake = useMutation({
    mutationFn: () => api.wake(agent.box_id),
    onSettled: () => cache.invalidateQueries({ queryKey: agentKeys.list(org) }),
  })
  return (
    <Frame
      title={agent.title || name}
      right={<Views agent={agent} views={['Terminal', 'Preview']} view={view} show={setView} />}
    >
      {agent.key_revoked ? (
        <p role="alert" className="px-3 py-2 text-meta">
          Key revoked. Start a new agent.
        </p>
      ) : (
        session.data && <KeyNotice info={session.data} />
      )}
      {agent.box_state === 'started' ? (
        <>
          <Pane open={view === 'Terminal'}>
            <BoxTerminal
              boxId={agent.box_id}
              boxName={agent.box_name}
              command={OPEN_PROGRAM}
              className="min-h-0 flex-1"
            />
          </Pane>
          {view === 'Preview' && (
            <Pane open>
              <AgentPreview boxId={agent.box_id} active working={false} />
            </Pane>
          )}
        </>
      ) : (
        <div className="m-auto grid max-w-md justify-items-center gap-3 p-8 text-center text-body">
          <p>
            This Box is asleep. Your files are still there.{' '}
            {!agent.account && !agent.key_revoked && 'If you signed in here, sign in again after it wakes.'}
          </p>
          <Button size="sm" disabled={wake.isPending} onClick={() => wake.mutate()}>
            {wake.isPending ? 'Waking…' : 'Wake'}
          </Button>
          {wake.isError && (
            <p role="alert" className="text-destructive-foreground">
              {problem(wake.error)}
            </p>
          )}
        </div>
      )}
    </Frame>
  )
}

/**
 * The first match retires a follow-up even if it starts or leaves the queue between reads.
 *
 * Dashboard sends → OpenCode returns ID → Dashboard reads that turn
 * Dashboard sends → Dashboard reads turn and keeps its ID in seen → OpenCode returns ID
 */
type Delivery = {
  sent: Sending
  receipt?: string
  seen?: ReadonlySet<string>
  hidden?: boolean
}

function OpenAgent({ agent }: { agent: ListedAgent }) {
  const { box_id: boxId, agent_id: agentId } = agent
  const { queues } = harness(agent.provider)
  const { api, org } = useAgentsApi()
  const cache = useQueryClient()
  const [view, setView] = useState<View>('Chat')
  // A view stays mounted once opened, so its shell or page survives a look at the chat.
  const [opened, setOpened] = useState<View[]>(['Chat'])
  const [signingIn, setSigningIn] = useState(false)
  const awake = agent.box_state === 'started'
  const task = cache.getQueryData<string>(agentKeys.task(org, agentId))
  const { history, earlier, state, now, latest, live, expectReply, expectNoReply, refresh } = useConversation(
    boxId,
    agentId,
    awake,
    !!task,
  )
  const accounts = useAgentAccounts()
  const session = useSessionKey(agent)
  const handoff = session.data?.fallback_agent
  const models = useAgentModels(agent)
  const inputRef = useRef<HTMLTextAreaElement>(null)
  const [attempt, setAttempt] = useState<{ revision: string; pending: boolean; error?: unknown }>()
  const switchKey = async (revision: string) => {
    // Lock Send on the click, through the read that confirms who pays for the next message.
    setAttempt({ revision, pending: true })
    let error
    try {
      await api.switchKey(boxId, revision)
    } catch (cause) {
      error = cause
    }
    const current = await session.refetch()
    setAttempt({ revision, pending: false, error })
    if (!error && current.isSuccess) inputRef.current?.focus()
  }

  const refreshAll = () =>
    Promise.all([
      refresh(),
      cache.invalidateQueries({ queryKey: agentKeys.list(org) }),
      cache.invalidateQueries({ queryKey: agentKeys.statuses(org) }),
    ])
  const wake = useMutation({ mutationFn: () => api.wake(boxId), onSettled: refreshAll })
  const act = useMutation({ mutationFn: (work: () => Promise<unknown>) => work(), onSettled: refreshAll })
  const [delivery, setDelivery] = useState<Delivery>()
  const { sent, receipt, seen } = delivery ?? {}

  /** The messages this page sent on to the running turn while they waited. */
  const [steered, setSteered] = useState<ReadonlySet<string>>(new Set())
  const steer = (id: string) => setSteered((ids) => new Set(ids).add(id))

  const held = history.data ?? NOTHING_READ
  const requests = state.data?.requests
  const messages = useUnchanged(useMemo(() => toMessages(held, requests), [held, requests]))
  const saved = useMemo(() => toQueue(held, steered), [held, steered])
  // A retry without cached data returns to pending. Keep the older list status out until the retry succeeds.
  const unavailable = state.isFetched && !state.isSuccess
  const status = unavailable ? 'unavailable' : now ? agentStatus(agent.box_state, now).status : agent.status
  // An account that was removed or expired since this page opened can be why the turn failed.
  const failedTurn = status === 'failed' ? latest?.id : undefined
  useEffect(() => {
    if (failedTurn) void cache.invalidateQueries({ queryKey: agentKeys.accounts(org) })
  }, [cache, org, failedTurn])
  const active = status === 'working' || status === 'needs_input'
  /** The turn that a reply belongs to. The one to stop can be older, when a message joined it. */
  const current = latest?.id ?? ''
  /** The turn that Stop and Send now act on. Unknown until the state or the items name one that runs. */
  const running = active && state.data ? (state.data.active_turn_id ?? unendedId(latest)) : undefined
  // An agent can accept a message seconds before it saves it. A turn that ended has saved all it will.
  const over = !act.isPending && !active && (sent?.as !== 'message' || sent.turn !== current)
  // Text can hide a duplicate while waiting, but only the same ID confirms delivery.
  const arrived = receipt ? held.turns.some((turn) => turn.id === receipt) : sent && hasArrived(sent, messages, saved)
  if (receipt && arrived) setDelivery(undefined)
  if (sent && seen && held.turns.some((turn) => !seen.has(turn.id))) {
    setDelivery({
      sent,
      seen: new Set([...seen, ...held.turns.map((turn) => turn.id)]),
      hidden: delivery?.hidden || arrived,
    })
  }
  const sending = !over && !arrived && !delivery?.hidden ? sent : undefined
  // A new agent opens before its first records and status are read.
  const opening = !!task && !(messages.length && state.data) && !history.error && !state.error
  const working = status === 'working' || (sent?.as === 'message' && (act.isPending || !!sending)) || opening

  const [stopped, setStopped] = useState<string>()
  /** Messages that wait after a stop. A new one goes behind them. */
  const parked = !!state.data?.resting && status === 'idle'
  const busy = parked
    ? 'Send or remove the waiting messages first'
    : active || working
      ? 'You can change this when the agent is done'
      : undefined
  const upload = async (files: Upload) => {
    for (const { path, file } of files) await api.upload(boxId, path, file)
  }
  /** After a lost answer: a message that neither waits nor started was taken back. */
  const isGone = async (id: string) => {
    const { items, turns } = await readNewest(api.items(boxId, agentId))
    return !turns.some((turn) => turn.id === id) && !items.some((item) => item.turn_id === id)
  }
  // The mutation shows the error; the composer takes the text back.
  const deliver = async (text: string, as: Sending['as'], work: () => Promise<{ id: string }>) => {
    const message = { text, as, before: saidIds(messages, saved), turn: current }
    const followUp = queues && as !== 'message'
    setDelivery({ sent: message, seen: followUp ? new Set() : undefined })
    if (as === 'message') expectReply()
    try {
      await act.mutateAsync(async () => {
        const { id } = await work()
        if (followUp) {
          setDelivery((pending) => {
            if (pending?.sent !== message) return pending
            return pending.seen?.has(id) ? undefined : { sent: message, receipt: id }
          })
        }
      })
    } catch (error) {
      setDelivery((pending) => (pending?.sent === message ? undefined : pending))
      if (as === 'message') expectNoReply()
      throw error
    }
  }
  const actions: ChatActions = {
    send: (text, files) => {
      setAttempt(undefined)
      const work = (options?: SendOptions) =>
        deliver(text, active || parked ? 'queued' : 'message', async () => {
          if (!awake) await api.wake(boxId)
          await upload(files)
          return api.send(boxId, agentId, text, options)
        })
      // The agent keeps its model until it is idle, so a message that waits does not change it.
      return busy || handoff ? work() : models.apply(work)
    },
    steer: async (text, files) => {
      if (!running) throw new Error('No turn is running')
      await deliver(text, 'steering', async () => {
        await upload(files)
        const receipt = await api.steer(boxId, agentId, running, text)
        steer(receipt.id)
        return receipt
      })
    },
    promote: (id) =>
      act.mutate(async () => {
        await api.promote(boxId, agentId, id)
        steer(id)
      }),
    remove: async (id) => {
      let known = true
      const work = async () => {
        try {
          await api.remove(boxId, agentId, id)
        } catch (error) {
          if (error instanceof BoxliteError && error.statusCode === 404)
            throw new Error('Messages cannot be taken back in this Box yet.')
          if (!isUnanswered(error)) throw error
          known = false
          const gone = await isGone(id)
          known = true
          if (!gone) throw error
        }
      }
      return act.mutateAsync(work).then(
        () => true,
        () => !known,
      )
    },
    stop: async () => {
      if (!running) return
      setStopped(running)
      act.mutate(() => api.interrupt(boxId, agentId, running), { onError: () => setStopped(undefined) })
    },
  }

  const plan = isClaudeChat(agent)
  const missingPayer = plan && (!session.data || session.isError)
  const account =
    !plan && session.data === null
      ? accounts.data?.items.find((item) => !item.id && item.provider === agent.account)
      : undefined
  const { short, key } = provider(agent.account ?? '', account?.name)
  const accountName = session.data ? payer(session.data) : agent.account ? short : null
  // The agent itself may only say that it could not finish.
  const expired = account?.status === 'expired'
  // Removing an account deletes the keys of its agents, and the list of agents can be older than that.
  const ended = !!agent.key_revoked || session.data?.status === 'revoked' || account?.status === 'none'
  // The newest one says why the last click did nothing.
  const failed = [act, wake, earlier].filter(({ isError }) => isError).sort((a, b) => b.submittedAt - a.submittedAt)[0]
  const failure = failed?.error ?? (history.data ? null : history.error)
  // An idle conversation is not read again by itself.
  const again = awake && failure === history.error ? history.refetch : undefined
  const queue =
    sending && sending.as !== 'message'
      ? [...saved, { id: 'sending', text: sending.text, steering: sending.as === 'steering' }]
      : saved
  const offer = session.data?.status === 'quota' ? session.data.next : undefined
  const error = attempt?.error
  const uncertain = !!error && isUnanswered(error)
  const stale = error instanceof BoxliteError && error.statusCode === 409
  // A failed poll keeps the last successful read, including the offer until the switch is confirmed.
  const awaitingPayer = !!attempt && (!error || uncertain || stale) && attempt.revision === offer?.revision
  // Even a conflict can leave the same offer eligible again by the time we reread it.
  const confirmAgain = awaitingPayer && !attempt?.pending && session.isSuccess
  const canSwitch =
    offer &&
    (!awaitingPayer || attempt?.pending || confirmAgain) &&
    !session.isError &&
    agent.account &&
    awake &&
    failedTurn &&
    now &&
    !now.state.active_turn_id &&
    !state.error &&
    !history.error &&
    !working &&
    !act.isPending &&
    !sending &&
    !queue.length
  const next = sending?.as === 'message' ? sending.text : undefined
  const first = useMemo(() => (task ? [userMessage('task', task)] : []), [task])
  const known = useMemo(
    () => (messages.some(({ role }) => role === 'user') ? messages : [...first, ...messages]),
    [messages, first],
  )
  const settled = useMemo(() => (next === undefined ? known : [...known, userMessage('sending', next)]), [known, next])
  const shown = useMemo(() => withLive(settled, live), [settled, live])
  const progress =
    next !== undefined && act.isPending ? (awake ? 'Sending' : 'Waking the Box') : working ? 'Working' : undefined

  return (
    <Frame
      title={agent.title || 'Untitled agent'}
      status={working ? 'working' : status}
      about={[harness(handoff ?? agent.provider).name, accountName, agent.repository]}
      right={
        <Views
          agent={agent}
          views={VIEWS}
          view={view}
          show={(item) => {
            setView(item)
            setOpened((items) => (items.includes(item) ? items : [...items, item]))
          }}
        />
      }
    >
      {!awake && (
        <div className="flex flex-wrap items-center gap-3 border-b border-border bg-muted px-4 py-2 text-body">
          <p className="min-w-0 flex-1 basis-56">
            {ended
              ? 'This Box is asleep. Wake it to see its files.'
              : shown.length
                ? 'This Box is asleep. A message wakes it.'
                : 'This Box is asleep. Its conversation is saved and shows once it wakes.'}
          </p>
          <Button size="sm" disabled={wake.isPending} onClick={() => wake.mutate()}>
            {wake.isPending ? 'Waking…' : 'Wake'}
          </Button>
        </div>
      )}
      <Pane open={view === 'Chat'}>
        <Responding.Provider
          value={{
            respond: (request, response) => act.mutate(() => api.respond(boxId, agentId, request, response)),
            busy: act.isPending || status === 'unavailable',
          }}
        >
          <AgentChat
            inputRef={inputRef}
            sendDisabled={
              status === 'unavailable' ||
              attempt?.pending ||
              awaitingPayer ||
              missingPayer ||
              (plan && session.data?.status === 'expired')
            }
            messages={shown}
            queues={queues}
            queueOnly={!!handoff}
            queue={queue}
            working={active || working}
            waiting={parked && !sending}
            reachable={!!running}
            stopping={!!running && stopped === running}
            progress={progress}
            actions={actions}
            readOnly={ended && !active}
            settings={
              !handoff &&
              models.data && (
                <ModelSettings
                  agent={agent.provider}
                  data={models.data}
                  choice={models.choice}
                  choose={models.choose}
                  busy={busy}
                  onOpen={() => void models.refetch()}
                />
              )
            }
            before={
              history.isLoading && awake && !shown.length ? (
                <div role="status" aria-label="Loading conversation" className="grid gap-4">
                  <Skeleton className="ml-auto h-10 w-2/3" />
                  <Skeleton className="h-24" />
                </div>
              ) : (
                history.data?.next && (
                  <Button
                    size="sm"
                    variant="outline"
                    className="justify-self-center"
                    disabled={earlier.isPending}
                    onClick={() => earlier.mutate()}
                  >
                    {earlier.isPending ? 'Loading…' : 'Show earlier messages'}
                  </Button>
                )
              )
            }
            notice={
              <>
                {status === 'unavailable' && (
                  <Button size="sm" variant="outline" disabled={state.isFetching} onClick={() => void state.refetch()}>
                    Retry status
                  </Button>
                )}
                {failure && (
                  <div role="alert" className="mb-2 flex flex-wrap items-center gap-3 text-body">
                    <p className="min-w-0 flex-1 basis-56 text-destructive-foreground">{problem(failure)}</p>
                    {again && (
                      <Button size="sm" variant="outline" disabled={history.isFetching} onClick={() => again()}>
                        Try again
                      </Button>
                    )}
                  </div>
                )}
                {ended ? (
                  <section
                    aria-label="Agent ended"
                    className="mb-3 flex flex-wrap items-center gap-3 rounded-control border border-warning-separator bg-warning-background p-3 text-body"
                  >
                    <p className="min-w-0 flex-1 basis-56 text-warning-foreground">
                      This agent can no longer use its account. Start a new agent to carry on.
                    </p>
                    <Button asChild size="sm">
                      <Link to={RoutePath.AGENTS}>New agent</Link>
                    </Button>
                  </section>
                ) : missingPayer ? (
                  <p role="status" className="mb-2 text-meta">
                    {session.isFetching ? (
                      'Checking who pays…'
                    ) : (
                      <>
                        Could not confirm who pays.{' '}
                        <Button variant="outline" size="sm" onClick={() => void session.refetch()}>
                          Try again
                        </Button>
                      </>
                    )}
                  </p>
                ) : session.data ? (
                  <KeyNotice info={session.data} plan={plan && !handoff}>
                    {plan && !handoff && active && session.data.status === 'quota' && (
                      <p>The Box stays running while Claude waits for the reset. Choose Stop to cancel.</p>
                    )}
                    {canSwitch && (
                      <div className="mt-2 flex flex-wrap items-center gap-2">
                        <p className="min-w-0 flex-1 basis-56">
                          Switch the whole Box to {payer(offer)}. Send a new message to continue.
                        </p>
                        <Button
                          size="sm"
                          type="button"
                          disabled={attempt?.pending}
                          onClick={() => void switchKey(offer.revision)}
                        >
                          {attempt?.pending
                            ? 'Switching…'
                            : confirmAgain
                              ? 'Confirm switch again'
                              : 'Switch and continue'}
                        </Button>
                        {confirmAgain && (
                          <Button
                            size="sm"
                            type="button"
                            variant="outline"
                            onClick={() => {
                              setAttempt(undefined)
                              inputRef.current?.focus()
                            }}
                          >
                            Back to message
                          </Button>
                        )}
                      </div>
                    )}
                    {!!error && (
                      <p role="alert" className="mt-2 text-destructive-foreground">
                        {uncertain
                          ? 'Switch not confirmed. It may still finish. Check the current payer before sending.'
                          : stale
                            ? 'Payer choice changed. Check the current payer before sending.'
                            : problem(error)}
                      </p>
                    )}
                    {awaitingPayer && !attempt?.pending && !confirmAgain && (
                      <p className="mt-2">Waiting for the Box to confirm the current payer.</p>
                    )}
                  </KeyNotice>
                ) : account?.message ? (
                  <p role="alert" className="mb-2 text-body text-destructive-foreground">
                    {account.message}
                  </p>
                ) : (
                  expired && (
                    <section
                      aria-label="Sign in"
                      className="mb-3 flex flex-wrap items-center gap-3 rounded-control border border-warning-separator bg-warning-background p-3 text-body"
                    >
                      <p className="min-w-0 flex-1 basis-56 text-warning-foreground">
                        Your {accountName} {key ? 'stopped working. Enter a new one' : 'sign-in expired. Sign in'} to
                        carry on with this agent.
                      </p>
                      <Button size="sm" onClick={() => setSigningIn(true)}>
                        {key ? 'Enter a key' : 'Sign in'}
                      </Button>
                    </section>
                  )
                )}
              </>
            }
          />
          <ConnectAccountDialog
            account={signingIn && agent.account ? agent.account : null}
            close={() => setSigningIn(false)}
          />
        </Responding.Provider>
      </Pane>
      {!awake && view !== 'Chat' && (
        <p className="m-auto p-8 text-body text-muted-foreground">Wake the Box to use this.</p>
      )}
      {awake && opened.includes('Terminal') && (
        <Pane open={view === 'Terminal'}>
          <BoxTerminal boxId={boxId} boxName={agent.box_name} className="min-h-0 flex-1" />
        </Pane>
      )}
      {awake && opened.includes('Preview') && (
        <Pane open={view === 'Preview'}>
          <AgentPreview boxId={boxId} active={view === 'Preview'} working={working} />
        </Pane>
      )}
    </Frame>
  )
}

function OpeningAgent({ task }: { task: string }) {
  const messages = useMemo(() => [userMessage('task', task)], [task])
  return <AgentChat messages={messages} queue={[]} working progress={PHASES.done} actions={idleActions} readOnly />
}

function FindAgent({ boxId, agentId }: { boxId: string; agentId: string }) {
  const { agents, readAt, error, retry } = useAgentList()
  const { org } = useAgentsApi()
  const task = useQueryClient().getQueryData<string>(agentKeys.task(org, agentId))
  // A list read before this page opened may be older than the agent.
  const [opened] = useState(() => Date.now())
  const agent = agents?.find((item) => item.box_id === boxId && item.agent_id === agentId)
  if (agent) {
    const Shown = agent.agent_id === 'terminal' ? TerminalAgent : OpenAgent
    return <Shown key={boxId + agentId} agent={agent} />
  }
  if (!error && (!agents || readAt < opened))
    return (
      <Frame title={task?.split('\n')[0] ?? 'Agent'} status={task ? 'working' : undefined}>
        {task ? (
          <OpeningAgent task={task} />
        ) : (
          <div role="status" aria-label="Loading agent" className="mx-auto grid w-full max-w-3xl gap-4 p-4">
            <Skeleton className="h-24" />
          </div>
        )}
      </Frame>
    )
  return (
    <Frame title="Agent">
      <div role="alert" className="m-auto grid justify-items-center gap-3 p-8 text-body">
        <p>{error ? problem(error) : 'This agent does not exist, or its Box was deleted.'}</p>
        <Button size="sm" variant="outline" onClick={() => retry()}>
          Try again
        </Button>
      </div>
    </Frame>
  )
}

export default function Agent() {
  const { startId, boxId = '', agentId = '' } = useParams()
  return startId ? <StartingAgent id={startId} /> : <FindAgent boxId={boxId} agentId={agentId} />
}
