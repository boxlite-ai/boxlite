// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { useRef, useState, type ReactNode } from 'react'
import { useMutation } from '@tanstack/react-query'
import { generatePath, Link, useLocation, useNavigate } from 'react-router-dom'
import { isUnanswered, type AgentAccount, type StartInput } from '@/api/agents'
import { Button } from '@/components/ui/button'
import { Command, CommandEmpty, CommandInput, CommandItem, CommandList } from '@/components/ui/command'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Check, ChevronDown, Github } from '@/components/ui/icon'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
import { RoutePath } from '@/enums/RoutePath'
import { useAgentAccounts, useAgentsApi } from '@/hooks/useAgents'
import { ConnectAccountDialog } from './ConnectAccountDialog'
import { harness, HARNESSES, type Mark, problem, provider } from './catalog'

const NO_REPOSITORY = 'No repository'

type Trigger = { label: string; value: string; disabled: boolean; Icon?: Mark }
function PickerButton({ label, value, Icon, ...props }: Trigger) {
  return (
    <Button {...props} type="button" variant="quiet" size="sm" aria-label={`${label}: ${value}`}>
      {Icon && <Icon aria-hidden className="size-4" />}
      <span className="max-w-52 truncate">{value}</span>
      <ChevronDown className="!size-3" />
    </Button>
  )
}
function Picker({ children, onOpen, ...button }: Trigger & { onOpen?: () => void; children: ReactNode }) {
  return (
    <DropdownMenu onOpenChange={(open) => open && onOpen?.()}>
      <DropdownMenuTrigger asChild disabled={button.disabled}>
        <PickerButton {...button} />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="min-w-60">
        <DropdownMenuLabel>{button.label}</DropdownMenuLabel>
        {children}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
function Option({
  on,
  note,
  Icon,
  children,
  ...props
}: {
  on: boolean
  note?: string
  Icon?: Mark
  disabled?: boolean
  onSelect: () => void
  children: ReactNode
}) {
  return (
    <DropdownMenuItem {...props}>
      {Icon && <Icon aria-hidden className="size-4" />}
      <span className="flex-1">{children}</span>
      {note && <span className="pl-4 text-meta text-muted-foreground">{note}</span>}
      <Check aria-label={on ? 'Selected' : undefined} className={on ? 'size-4' : 'size-4 opacity-0'} />
    </DropdownMenuItem>
  )
}
/** For a provider with hundreds of models. */
function ModelSearch({
  model,
  models,
  disabled,
  onOpen,
  pick,
}: {
  model: string
  models: string[]
  disabled: boolean
  onOpen: () => void
  pick: (model: string) => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        if (next) onOpen()
        setOpen(next)
      }}
    >
      <PopoverTrigger asChild>
        <PickerButton label="Model" disabled={disabled} value={modelName(model)} />
      </PopoverTrigger>
      <PopoverContent align="start" className="w-96 max-w-[calc(100vw-2rem)] p-0">
        <Command defaultValue={model}>
          <CommandInput placeholder="Search models" aria-label="Search models" />
          <CommandList>
            <CommandEmpty>No model has this name.</CommandEmpty>
            {models.map((item) => (
              <CommandItem
                key={item}
                value={item}
                onSelect={() => {
                  pick(item)
                  setOpen(false)
                }}
              >
                <span className="flex-1 break-all">{modelName(item)}</span>
                {item === model && <Check aria-label="Selected" className="size-4" />}
              </CommandItem>
            ))}
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  )
}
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
      <PopoverContent align="start" className="w-80">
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
            <input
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
              className="min-w-0 flex-1 rounded-control border border-border bg-background px-3 py-1.5 text-body"
            />
            <Button type="submit" size="sm">
              Use
            </Button>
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
/** From here on, finding a model by reading the list takes longer than typing a part of its name. */
const SEARCHABLE = 12
const modelName = (model: string) => model.slice(model.indexOf('/') + 1)

/** A start that failed comes back here with what the person asked for. */
export type StartDraft = { draft?: StartInput }

export function AgentPrompt() {
  const { draft } = (useLocation().state ?? {}) as StartDraft
  const { api } = useAgentsApi()
  const navigate = useNavigate()
  const { data: accounts, isError, error, isFetching, refetch } = useAgentAccounts()
  const [task, setTask] = useState(draft?.task ?? '')
  const [agent, setAgent] = useState(draft?.agent ?? 'opencode')
  const [picked, setPicked] = useState(draft?.account ?? '')
  const [chosenModel, setModel] = useState(draft?.model ?? '')
  const [repository, setRepository] = useState(draft?.repository ?? '')
  const [connecting, setConnecting] = useState(false)

  const { Mark: AgentMark, name, accounts: allowed, terminal } = harness(agent)
  const known = (accounts ?? []).filter((account) => allowed.includes(account.provider))
  // One that this server does not offer at all is only in the way here. Agent accounts lists it.
  const offered = known.filter((account) => account.status !== 'unavailable' || account.message)
  const choices = (offered.length ? offered : known).sort(
    (a, b) => Number(b.status === 'connected') - Number(a.status === 'connected'),
  )
  const account =
    choices.find((choice) => choice.provider === picked) ??
    choices.find((choice) => choice.status === 'connected') ??
    choices.find((choice) => choice.status !== 'unavailable') ??
    choices[0]
  const models = account?.models[agent] ?? []
  // The same model stays chosen when the agent changes, whatever that agent calls it.
  const model = models.find((item) => modelName(item) === modelName(chosenModel)) ?? models[0] ?? ''
  const ready = account?.status === 'connected'
  const unlisted = ready && !models.length

  /** The start whose answer got lost. Asking for the same again repeats its key, so there is still one agent. */
  const unanswered = useRef<{ input: string; key: string }>(undefined)
  const start = useMutation({
    mutationFn: (choices: StartInput) => {
      const input = JSON.stringify(choices)
      if (unanswered.current?.input !== input) unanswered.current = { input, key: crypto.randomUUID() }
      const { key } = unanswered.current
      return terminal ? api.open(choices.agent, key) : api.start(choices, key)
    },
    onSuccess: ({ id }, draft) =>
      navigate(generatePath(RoutePath.AGENT_START, { startId: id }), { state: { draft } satisfies StartDraft }),
    onError: (error) => {
      if (!isUnanswered(error)) unanswered.current = undefined
      // The model may have been withdrawn since the list was read.
      void refetch()
    },
  })
  const blocked =
    !(terminal || task.trim()) || !account || account.status === 'unavailable' || unlisted || start.isPending
  const begin = () =>
    start.mutate({ task: task.trim(), agent, account: account.provider, model, repository: repository || undefined })
  function submit() {
    if (blocked) return
    if (ready || terminal) begin()
    else setConnecting(true)
  }
  /** A choice made while a start is on its way could send a second one. */
  const disabled = start.isPending
  /** A new choice clears what went wrong with the last one. */
  const choose = (pick: () => void) => () => {
    start.reset()
    pick()
  }
  const shown = account && provider(account.provider, account.name)
  return (
    <>
      <form
        aria-label="Start an agent"
        onSubmit={(event) => {
          event.preventDefault()
          submit()
        }}
        className="rounded-surface border border-border bg-card p-3 focus-within:border-border-selected"
      >
        {terminal ? (
          <p className="p-1.5 text-body text-muted-foreground">
            {name} opens in its own terminal, where you sign in to your plan. When its Box stops, {name} ends and you
            sign in again. It runs only while you are the only member here, so push your work before anyone joins.
          </p>
        ) : (
          <textarea
            rows={3}
            aria-label="Task"
            value={task}
            placeholder="Fix the failing tests in my repo"
            className="block max-h-80 w-full resize-none bg-transparent p-1.5 text-em [field-sizing:content] placeholder:text-muted-foreground focus:outline-none"
            onChange={(event) => setTask(event.target.value)}
            onKeyDown={(event) => {
              if (event.key !== 'Enter' || event.shiftKey || event.nativeEvent.isComposing) return
              event.preventDefault()
              submit()
            }}
          />
        )}
        <div className="mt-2 flex flex-wrap items-center gap-1">
          <Picker disabled={disabled} label="Agent" value={name} Icon={AgentMark}>
            {Object.entries(HARNESSES).map(([id, item]) => (
              <Option key={id} on={id === agent} Icon={item.Mark} onSelect={choose(() => setAgent(id))}>
                {item.name}
              </Option>
            ))}
          </Picker>
          {shown && account.status !== 'in_box' && (
            <Picker
              disabled={disabled}
              label="Account"
              value={
                { connected: '', expired: 'Sign in to ', none: 'Connect ', in_box: '', unavailable: '' }[
                  account.status
                ] +
                shown.short +
                (account.status === 'unavailable'
                  ? account.message
                    ? ' (not available here)'
                    : ' (not available yet)'
                  : '')
              }
              Icon={shown.Mark}
            >
              {choices.map((choice) => {
                const item = provider(choice.provider, choice.name)
                return (
                  <Option
                    key={choice.provider}
                    on={choice === account}
                    Icon={item.Mark}
                    disabled={choice.status === 'unavailable'}
                    note={choice.message ? 'Not available here' : accountNote[choice.status]}
                    onSelect={choose(() => setPicked(choice.provider))}
                  >
                    {item.name}
                  </Option>
                )
              })}
              <DropdownMenuSeparator />
              <DropdownMenuItem asChild>
                <Link to={RoutePath.AGENT_ACCOUNTS}>Manage agent accounts</Link>
              </DropdownMenuItem>
            </Picker>
          )}
          {model && models.length > SEARCHABLE && (
            <ModelSearch
              model={model}
              models={models}
              disabled={disabled}
              onOpen={() => void refetch()}
              pick={(item) => choose(() => setModel(item))()}
            />
          )}
          {model && models.length <= SEARCHABLE && (
            <Picker disabled={disabled} label="Model" value={modelName(model)} onOpen={() => void refetch()}>
              {models.map((item) => (
                <Option key={item} on={item === model} onSelect={choose(() => setModel(item))}>
                  {modelName(item)}
                </Option>
              ))}
            </Picker>
          )}
          {!terminal && <RepositoryPicker disabled={disabled} value={repository} pick={setRepository} />}
          <Button type="submit" className="ml-auto" disabled={blocked}>
            {terminal ? (start.isPending ? 'Opening…' : 'Open') : start.isPending ? 'Starting…' : 'Start'}
          </Button>
        </div>
      </form>
      {start.isError && (
        <p role="alert" className="mt-2 text-body text-destructive-foreground">
          {isUnanswered(start.error)
            ? `No answer from the server. Press ${terminal ? 'Open' : 'Start'} again.`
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
      <ConnectAccountDialog
        account={connecting && account ? account.provider : null}
        close={() => setConnecting(false)}
        // An account whose models could not be read cannot start an agent yet; the page then says so.
        connected={() => !unlisted && begin()}
        next={unlisted ? undefined : 'Connected. Starting your agent…'}
      />
    </>
  )
}
