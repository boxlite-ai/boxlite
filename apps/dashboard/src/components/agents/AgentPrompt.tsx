// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useRef, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import { generatePath, Link, useLocation, useNavigate } from 'react-router-dom'
import { isUnanswered, type AgentAccount, type FallbackAgent, type StartInput } from '@/api/agents'
import { Button } from '@/components/ui/button'
import { DropdownMenuItem, DropdownMenuSeparator } from '@/components/ui/dropdown-menu'
import { ArrowUp, Github, KeyRound } from '@/components/ui/icon'
import { Input } from '@/components/ui/input'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
import { RoutePath } from '@/enums/RoutePath'
import { useAgentAccounts, useAgentsApi } from '@/hooks/useAgents'
import { ClaudePlanDialog, ConnectAccountDialog } from './ConnectAccountDialog'
import { accountId, accountProvider, harness, HARNESSES, payer, planLimit, problem } from './catalog'
import { modelName, ModelPicker, Option, Picker, PickerButton } from './pickers'

const NO_REPOSITORY = 'No repository'

function RepositoryPicker({
  value,
  disabled,
  pick,
}: {
  value: string
  disabled: boolean
  pick: (value: string) => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <PickerButton label="Repository" disabled={disabled} value={value || NO_REPOSITORY} Icon={Github} />
      </PopoverTrigger>
      <PopoverContent align="start" className="w-80 max-w-[calc(100vw-2rem)]">
        <form
          className="grid gap-2"
          onSubmit={(event) => {
            event.preventDefault()
            event.stopPropagation()
            pick(String(new FormData(event.currentTarget).get('repository')).trim())
            setOpen(false)
          }}
        >
          <label htmlFor="agent-repository" className="text-body font-semibold">
            Public GitHub repository
          </label>
          <div className="flex gap-2">
            <Input
              id="agent-repository"
              name="repository"
              defaultValue={value}
              placeholder="owner/name"
              pattern="[A-Za-z0-9_.\-]+/[A-Za-z0-9_.\-]+"
              title="owner/name"
              autoComplete="off"
              spellCheck={false}
              // Password managers read "name" as a login field and cover the picker.
              data-lpignore="true"
              data-1p-ignore
              data-bwignore
              className="flex-1"
            />
            <Button type="submit">Use</Button>
          </div>
          {value && (
            <Button
              type="button"
              size="sm"
              variant="quiet"
              className="justify-self-start"
              onClick={() => {
                pick('')
                setOpen(false)
              }}
            >
              Remove repository
            </Button>
          )}
        </form>
      </PopoverContent>
    </Popover>
  )
}

const accountNote: Record<AgentAccount['status'], string> = {
  connected: '',
  expired: 'Sign in again',
  none: 'Not connected',
  in_box: '',
  unavailable: 'Not available yet',
}
function choicesFor(agent: string, accounts: AgentAccount[], canManage: boolean, automaticFallback: boolean) {
  const known = accounts.filter((account) => {
    if (account.provider === 'claude-plan')
      return (
        agent === 'claude' &&
        (account.status === 'none' ||
          (account.status === 'expired' && (account.scope === 'personal' || canManage)) ||
          (account.status === 'connected' && !!account.models.claude?.length))
      )
    if (account.status === 'connected')
      return !!account.models[agent] || (agent === 'opencode' && !Object.keys(account.models).length)
    return !account.id && harness(agent).accounts.includes(account.provider)
  })
  const offered = known.filter((account) => account.status !== 'unavailable' || account.message)
  const withPlans = known.some((account) => account.provider === 'claude-plan')
  const skipLimited =
    automaticFallback &&
    known.some((account) => account.provider === 'claude-plan' && account.status === 'connected' && !planLimit(account))
  const rank = (account: AgentAccount) => {
    if (withPlans && account.status === 'connected') {
      if (skipLimited && planLimit(account)) return 5
      const personal = account.scope !== 'organization'
      const priority = account.provider === 'claude-plan' ? 2 : Number(!!account.is_default)
      return 6 + (personal ? 3 : 0) + priority
    }
    if (account.status === 'connected')
      return 5 + Number(account.scope !== 'organization') + 2 * Number(!!account.is_default)
    if (account.status === 'unavailable') return 0
    if (account.provider === 'claude-plan') return account.status === 'expired' ? 4 : 3
    if (agent === 'codex' && account.provider === 'chatgpt') return 3
    return account.status === 'in_box' ? 2 : 1
  }
  return (offered.length ? offered : known).sort((a, b) => rank(b) - rank(a))
}

function FallbackKeys({
  options,
  ids,
  change,
  turnOff,
  disabled,
}: {
  options: AgentAccount[]
  ids: string[]
  change: (next: string[]) => void
  turnOff: () => void
  disabled: boolean
}) {
  if (!options.length && !ids.length) return null
  const name = (id: string) => {
    const item = options.find((candidate) => candidate.id === id)
    return item?.provider === 'claude-plan' ? payer(item) : (item?.label ?? 'Unavailable')
  }
  return (
    <details className="mt-2 border-t border-border pt-2 text-meta">
      <summary className="cursor-pointer rounded-control px-1.5 py-1 focus-visible:outline-ring [overflow-wrap:anywhere]">
        {options[0]?.provider === 'claude-plan' ? 'Fallback plans' : 'Fallback'} ·{' '}
        {ids.length ? ids.map(name).join(' → ') : 'Off'}
      </summary>
      <fieldset disabled={disabled} className="grid gap-1 px-1.5">
        <legend className="py-1 text-muted-foreground">
          On quota, try up to four accounts in the order you select.
        </legend>
        {options.map((item) => {
          const id = accountId(item)
          const position = ids.indexOf(id)
          return (
            <label key={id} className="flex min-h-7 items-center gap-2 [overflow-wrap:anywhere]">
              <input
                type="checkbox"
                checked={position !== -1}
                disabled={position === -1 && ids.length >= 4}
                onChange={() => change(position === -1 ? [...ids, id] : ids.filter((value) => value !== id))}
              />
              {position !== -1 && `${position + 1}. `}
              {payer(item)}
              {planLimit(item) && ' · ' + planLimit(item)}
            </label>
          )
        })}
        {!!ids.length && (
          <Button className="justify-self-start" type="button" variant="outline" size="sm" onClick={turnOff}>
            Turn off fallback
          </Button>
        )}
      </fieldset>
    </details>
  )
}

function fallbackAgents(items: AgentAccount[], shared?: boolean, personalOnly?: boolean) {
  return items.flatMap((item) => {
    if (item.status !== 'connected' || (personalOnly && item.scope === 'organization')) return []
    const provider = accountProvider(item)
    if (item.provider === 'chatgpt' ? shared !== false : !provider.key) return []
    return (['codex', 'opencode'] as const).flatMap((agent) => {
      const models = item.models[agent]
      if (!models?.length) return []
      const name = item.id ? `${payer(item)} · ${provider.short}` : `${provider.short} · Personal`
      return [
        {
          label: harness(agent).name + ' · ' + name,
          models,
          input: { agent, account: item.provider, credential_id: item.id, model: models[0] },
        },
      ]
    })
  })
}

/** A start that failed comes back here with what the person asked for. */
type Draft = StartInput & { terminal: boolean }
export type StartDraft = { draft?: Draft }

export function AgentPrompt() {
  const { draft } = (useLocation().state ?? {}) as StartDraft
  const { api, org } = useAgentsApi()
  const navigate = useNavigate()
  const { data: accounts, isError, error, isFetching, refetch } = useAgentAccounts()
  const [task, setTask] = useState(draft?.task ?? '')
  const [agent, setAgent] = useState(draft?.agent ?? 'opencode')
  const [picked, setPicked] = useState(draft?.credential_id ?? draft?.account ?? '')
  // An explicit empty selection stays off, including when returning from a failed start.
  const [pickedFallback, setFallback] = useState<string[] | undefined>(draft ? (draft.fallback_ids ?? []) : undefined)
  // Undefined permits the single-member ChatGPT default. Null explicitly declines it.
  const [pickedAgent, setPickedAgent] = useState<FallbackAgent | null | undefined>(
    draft ? (draft.fallback_agent ?? null) : undefined,
  )
  const [chosenModel, setModel] = useState(draft ? modelName(draft.model, draft.agent) : '')
  const [repository, setRepository] = useState(draft?.repository ?? '')
  const [linked, setLinked] = useState(draft?.terminal === true && draft.account === 'chatgpt')
  const [connecting, setConnecting] = useState<AgentAccount | null>(null)

  const { Mark: AgentMark, name } = harness(agent)
  const automaticFallback = accounts?.claude_automatic_fallback !== false
  const available = (name: string) => choicesFor(name, accounts?.items ?? [], !!accounts?.can_manage, automaticFallback)
  const choices = available(agent)
  const selected = choices.find((choice) => accountId(choice) === picked)
  const account = selected ?? choices[0]
  const inBox = account?.status === 'in_box'
  const models = account?.models[agent] ?? []
  // The same model stays chosen when the agent changes, whatever that agent calls it.
  const model = models.find((item) => modelName(item, agent) === chosenModel) ?? models[0] ?? ''
  const ready = account?.status === 'connected'
  const unlisted = ready && !models.length
  const codexPlan = agent === 'codex' && account?.provider === 'chatgpt' && !account.id
  const claudePlan = account?.provider === 'claude-plan'
  const needsSignIn = (codexPlan || claudePlan) && (account.status === 'none' || account.status === 'expired')
  const canLink =
    codexPlan &&
    ready &&
    !accounts?.shared &&
    choices.some((choice) => choice.provider === 'codex-cli' && choice.status === 'in_box')
  const terminal = inBox || linked
  const missingTerminal = linked && !canLink && !needsSignIn
  const fallbackOff = claudePlan && !automaticFallback
  const allowHandoff = claudePlan && ready && automaticFallback
  const targets =
    allowHandoff && accounts ? fallbackAgents(accounts.items, accounts.shared, accounts.claude_personal_only) : []
  const handoff =
    pickedAgent === undefined
      ? targets.find(({ input }) => input.agent === 'codex' && input.account === 'chatgpt' && !input.credential_id)
          ?.input
      : allowHandoff
        ? pickedAgent
        : undefined
  const target =
    handoff &&
    targets.find(
      ({ input, models }) =>
        input.agent === handoff.agent &&
        input.account === handoff.account &&
        input.credential_id === handoff.credential_id &&
        models.includes(handoff.model),
    )
  const alternatives =
    !fallbackOff && account?.id && account.provider !== 'opencode-go'
      ? choices.filter(
          (item) =>
            item.id &&
            item.id !== account.id &&
            account.fallback_ids_by_model?.[`${agent}/${model}`]?.includes(item.id) &&
            item.provider === account.provider &&
            item.models[agent]?.includes(model),
        )
      : []
  const fallback = fallbackOff
    ? []
    : (pickedFallback ??
      (claudePlan
        ? alternatives
            .filter((item) => !planLimit(item))
            .slice(0, 4)
            .map(accountId)
        : []))

  /** The start whose answer got lost. Asking for the same again repeats its key, so there is still one agent. */
  const unanswered = useRef<{ input: string; key: string }>(undefined)
  const start = useMutation({
    mutationFn: (draft: Draft) => {
      const input = JSON.stringify(draft)
      if (unanswered.current?.input !== input) unanswered.current = { input, key: crypto.randomUUID() }
      const { key } = unanswered.current
      const { terminal, ...choices } = draft
      if (!terminal) return api.start(choices, key)
      const options = { task: choices.task || undefined, repository: choices.repository }
      return choices.account === 'chatgpt'
        ? api.open({ ...options, agent: 'codex', account: 'chatgpt', model: choices.model }, key)
        : api.open({ ...options, agent: choices.agent }, key)
    },
    onError: (error, submitted) => {
      if (!isUnanswered(error)) unanswered.current = undefined
      else if (submitted.account === 'claude-plan') {
        // A quota update can change both the default payer and the automatic fallback order.
        // Pin even an empty list so an unchanged retry keeps the original idempotency key.
        setPicked(submitted.credential_id ?? submitted.account)
        setFallback(submitted.fallback_ids ?? [])
        setPickedAgent(submitted.fallback_agent ?? null)
        setModel(submitted.model)
      }
      // The model may have been withdrawn since the list was read.
      void refetch()
    },
  })
  const retry = start.isError && isUnanswered(start.error) && start.variables.account === 'claude-plan'
  const missingModel = ((linked && canLink && !unlisted) || (retry && ready)) && chosenModel !== model
  const stale =
    (!!picked && !selected) ||
    (retry && fallbackOff && (!!pickedFallback?.length || !!pickedAgent)) ||
    (!!handoff && !target) ||
    fallback.some((id) => !alternatives.some((item) => item.id === id))
  const blocked =
    !(terminal || needsSignIn || task.trim()) ||
    !account ||
    stale ||
    missingTerminal ||
    missingModel ||
    account.status === 'unavailable' ||
    unlisted ||
    start.isPending
  // A per-call callback belongs to this mounted prompt. Starting can finish on another page.
  const begin = () =>
    start.mutate(
      {
        terminal,
        task: task.trim(),
        agent,
        account: account.provider,
        model,
        repository: repository || undefined,
        credential_id: account.id,
        fallback_ids: fallback.length ? fallback : undefined,
        fallback_agent: handoff ?? undefined,
      },
      {
        onSuccess: ({ id }, draft) =>
          navigate(generatePath(RoutePath.AGENT_START, { startId: id }), { state: { draft } satisfies StartDraft }),
      },
    )
  function submit() {
    if (blocked) return
    if (ready || inBox) begin()
    else {
      setPicked(accountId(account))
      setConnecting(account)
    }
  }
  /** A choice made while a start is on its way could send a second one. */
  const disabled = start.isPending
  const startAfterSignIn = ready && !blocked && !codexPlan
  const prefix = account?.status === 'expired' ? 'Sign in to ' : account?.status === 'none' ? 'Connect ' : ''
  const action = needsSignIn ? prefix + (claudePlan ? 'Claude' : 'ChatGPT') : terminal ? 'Open' : 'Start'
  /** A new choice clears what went wrong with the last one. */
  const choose = (pick: () => void) => () => {
    start.reset()
    setFallback(claudePlan && pickedFallback?.length === 0 ? [] : undefined)
    pick()
  }
  const shown = account && accountProvider(account, accounts?.items)
  const pickModel = (item: string) => {
    setPicked(accountId(account))
    setModel(modelName(item, agent))
  }
  const chooseTarget = (selection: FallbackAgent | null) => {
    if (retry) start.reset()
    setPicked(accountId(account))
    setPickedAgent(selection)
  }
  return (
    <>
      <form
        aria-label="Start an agent"
        onSubmit={(event) => {
          event.preventDefault()
          submit()
        }}
        className="agent-composer"
      >
        {inBox && (
          <p className="p-1.5 text-meta text-muted-foreground">
            {agent === 'codex'
              ? 'In the terminal, choose “Sign in with Device Code”. Stopping the Box clears your sign-in and chat history but keeps your files.'
              : `${name} opens in its own terminal. Sign in there. Stopping the Box clears your sign-in and keeps your files.`}
            {agent === 'gemini' && ' Choose a personal or Google Cloud account in Antigravity.'}
          </p>
        )}
        <textarea
          rows={3}
          aria-label="Task"
          readOnly={disabled}
          value={task}
          placeholder={terminal ? 'Task (optional)' : 'What should your agent work on?'}
          className="block max-h-80 min-h-20 w-full resize-none bg-transparent px-1.5 py-1 text-em leading-relaxed [field-sizing:content] placeholder:text-muted-foreground focus:outline-none"
          onChange={(event) => {
            if (retry) start.reset()
            setTask(event.target.value)
          }}
          onKeyDown={(event) => {
            if (event.key !== 'Enter' || event.shiftKey || event.nativeEvent.isComposing) return
            event.preventDefault()
            submit()
          }}
        />
        <div className="agent-composer-tools">
          <Picker disabled={disabled} label="Agent" value={name} Icon={AgentMark}>
            {Object.entries(HARNESSES).map(([id, item]) => (
              <Option
                key={id}
                on={id === agent}
                Icon={item.Mark}
                disabled={!available(id).some((entry) => entry.status !== 'unavailable' || entry.message)}
                onSelect={choose(() => {
                  const options = available(id)
                  setPicked(options.some((entry) => accountId(entry) === picked) ? picked : '')
                  if (id !== agent) setLinked(false)
                  setAgent(id)
                })}
              >
                {item.name}
              </Option>
            ))}
          </Picker>
          {shown && (
            <Picker
              disabled={disabled}
              label="Account"
              value={
                (needsSignIn ? '' : prefix) +
                (account.label ?? shown.short) +
                (account.status === 'unavailable'
                  ? account.message
                    ? ' (not available here)'
                    : ' (not available yet)'
                  : '')
              }
              Icon={shown.Mark}
            >
              {choices.map((choice) => {
                const item = accountProvider(choice, accounts?.items)
                return (
                  <Option
                    key={accountId(choice)}
                    on={choice === account}
                    Icon={item.Mark}
                    disabled={choice.status === 'unavailable'}
                    note={choice.message ? 'Not available here' : (planLimit(choice) ?? accountNote[choice.status])}
                    onSelect={choose(() => {
                      if (choice !== selected) setLinked(false)
                      setPicked(accountId(choice))
                    })}
                  >
                    {choice.id ? payer(choice) + ' · ' + item.short : item.name}
                  </Option>
                )
              })}
              <DropdownMenuSeparator />
              <DropdownMenuItem asChild>
                <Link to={RoutePath.AGENT_ACCOUNTS}>
                  <KeyRound aria-hidden />
                  Manage agent accounts
                </Link>
              </DropdownMenuItem>
            </Picker>
          )}
          {ready && model && (
            <ModelPicker
              agent={agent}
              model={model}
              models={models}
              disabled={disabled}
              onOpen={() => void refetch()}
              pick={(item) => choose(() => pickModel(item))()}
            />
          )}
          <RepositoryPicker
            disabled={disabled}
            value={repository}
            pick={(value) => {
              if (retry) start.reset()
              setRepository(value)
            }}
          />
          {(canLink || linked) && (
            <label className="flex min-h-9 cursor-pointer items-center gap-2 text-body">
              <input
                type="checkbox"
                className="accent-primary"
                checked={linked}
                disabled={disabled}
                onChange={choose(() => {
                  if (!linked) pickModel(model)
                  setLinked(!linked)
                })}
              />
              Open in terminal
            </label>
          )}
          <Button type="submit" className="ml-auto w-full xs:w-auto" disabled={blocked}>
            {start.isPending ? (terminal ? 'Opening…' : 'Starting…') : action}
            <ArrowUp aria-hidden />
          </Button>
        </div>
        {account?.message && (
          <p role="alert" className="p-1.5 text-meta text-warning-foreground">
            {account.message}
          </p>
        )}
        {account && shown && (ready || inBox) && !account.name && (
          <p className="px-1.5 pt-2 text-meta text-muted-foreground [overflow-wrap:anywhere]">
            Model usage · {payer(account)} · {shown.short}
            {planLimit(account) && <span className="block text-warning-foreground">{planLimit(account)}</span>}
            {accounts?.shared && !inBox && (
              <span className="block">
                {claudePlan
                  ? 'Anyone with access to this Box can spend on this plan.'
                  : 'Members with Box access can spend on this key.'}
              </span>
            )}
          </p>
        )}
        <FallbackKeys
          options={alternatives}
          ids={fallback}
          turnOff={() => {
            chooseTarget(null)
            setFallback([])
          }}
          change={(ids) => {
            if (retry) start.reset()
            setPicked(accountId(account))
            setFallback(ids)
          }}
          disabled={disabled}
        />
        {(targets.length > 0 || !!handoff) && (
          <div className="flex flex-wrap items-center gap-2 px-1.5 pt-2 text-meta">
            <span>After Claude plans reach their limits</span>
            <Picker
              label="Fallback agent"
              value={target?.label ?? (handoff ? 'Unavailable' : 'Off')}
              disabled={disabled}
            >
              <Option on={!handoff} onSelect={() => chooseTarget(null)}>
                Off
              </Option>
              {targets.map((option) => (
                <Option
                  key={option.input.agent + '/' + (option.input.credential_id ?? option.input.account)}
                  on={target === option}
                  onSelect={() => chooseTarget(option.input)}
                >
                  {option.label}
                </Option>
              ))}
            </Picker>
            {target && handoff && (
              <>
                <ModelPicker
                  label="Fallback model"
                  agent={handoff.agent}
                  model={handoff.model}
                  models={target.models}
                  disabled={disabled}
                  pick={(model) => chooseTarget({ ...handoff, model })}
                />
                <p className="basis-full text-muted-foreground [overflow-wrap:anywhere]">
                  {handoff.account === 'chatgpt'
                    ? `${harness(handoff.agent).name} will use your ChatGPT plan for the rest of this chat.`
                    : `After the switch, this chat uses ${target.label}. API charges may apply.`}
                </p>
              </>
            )}
          </div>
        )}
        {claudePlan && ready && (!handoff || fallback.length > 0) && (
          <p className="px-1.5 pt-2 text-meta text-muted-foreground">
            {fallback.length > 0 && 'Claude can spend on the selected fallback plans. '}
            {!handoff && 'The Box stays running if Claude waits for a reset. Choose Stop to cancel.'}
          </p>
        )}
        {(stale || missingTerminal || missingModel) && (
          <p role="alert" className="p-1.5 text-meta text-warning-foreground">
            {stale
              ? 'An account is unavailable. Select an account again.'
              : missingModel
                ? 'The selected model is unavailable. Choose a model again.'
                : 'The terminal is unavailable. Clear Open in terminal to use chat.'}
          </p>
        )}
      </form>
      {start.isError && (
        <p role="alert" className="mt-2 text-body text-destructive-foreground">
          {retry && (stale || missingModel || !ready)
            ? 'The original request may still be running. Check Agents before starting another.'
            : isUnanswered(start.error)
              ? `No answer from the server. Press ${action} again.`
              : problem(start.error)}
        </p>
      )}
      {(isError || unlisted) && (
        <p role="alert" className="mt-2 flex flex-wrap items-center gap-2 text-body text-destructive-foreground">
          {isError ? problem(error) : 'Could not load the models of this account.'}
          <Button size="sm" variant="outline" disabled={isFetching} onClick={() => void refetch()}>
            Try again
          </Button>
        </p>
      )}
      {connecting?.provider === 'claude-plan' ? (
        <ClaudePlanDialog
          key={org}
          plans={accounts?.items ?? []}
          account={connecting.id ? connecting : undefined}
          canManage={!!accounts?.can_manage && !accounts.claude_personal_only}
          connected={setPicked}
          close={() => setConnecting(null)}
        />
      ) : (
        <ConnectAccountDialog
          account={connecting?.provider ?? null}
          close={() => setConnecting(null)}
          // An account whose models could not be read cannot start an agent yet; the page then says so.
          connected={() => startAfterSignIn && begin()}
          next={startAfterSignIn ? 'Connected. Starting your agent…' : undefined}
        />
      )}
    </>
  )
}
