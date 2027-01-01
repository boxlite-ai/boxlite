/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { AgentEmptyState } from '../AgentEmptyState'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { ChevronDown } from '@/components/ui/icon'
import { useAppMutation } from '@/hooks/mutations/useAppMutations'
import { useAppEnvironments, useAppSecrets } from '@/hooks/queries/useAppsQuery'
import { useLatestRequest } from '@/hooks/useLatestRequest'
import type { AppDetail } from '@/lib/apps/types'
import { useAppsScope } from '@/lib/apps/client'
import { handleApiError } from '@/lib/error-handling'
import { cn } from '@/lib/utils'
import { useEffect, useRef, useState } from 'react'
import { useSearchParams } from 'react-router-dom'
import { toast } from 'sonner'
import { useConfirm } from '../confirm'
import {
  EmptyNote,
  FlatButton,
  GridHeader,
  GridRow,
  HoverActions,
  MoreButton,
  SectionTitle,
  TEXT_INPUT,
  DIALOG_FRAME,
} from '../spec'
import { Screen, ToolButton } from '../SubNav'
import { useAppAction } from '../useAppAction'
import { Tag } from '../viz'

// Variables are what the app's services start with: plain values and secret
// references in one list, the way the app sees them. There is no draft state:
// each save is one deployment of this environment, which restarts the services
// with the new values (no rebuild) and is listed in Deployments like any other.
// Secrets stay in the control plane's org store and are never shown. What
// BoxLite sets on its own is listed read-only underneath.

const ENV_GRID = 'grid-cols-[240px_minmax(0,1fr)_minmax(0,1.1fr)_120px_120px] gap-x-4'
// The control plane checks names with the same rules as boxlite.toml (VARIABLE_NAME_RE and the
// platform names of @microcloud/shared); these mirror them so the form can say so before saving.
const NAME_RE = /^[A-Z_][A-Z0-9_]*$/
const PLATFORM_RE = /^(BOXLITE_.*|DATABASE_URL|PORT)$/

interface Row {
  name: string
  value: string
  kind: string
  usedBy: string
  secret: boolean
  missing?: boolean
  raw?: string
  /** Saved, but the release serving now still has the old value. */
  pending?: boolean
}

/** What the control plane answered with: the deployment the save started. */
const deployingNote = (app: AppDetail | null) => (app?.releases[0] ? ` · deploying ${app.releases[0].id}` : '')

/** Parses KEY=VALUE lines; ignores blanks and comments, strips matching quotes. */
function parseDotenv(text: string): { values: Record<string, string>; invalid: number[] } {
  const values: Record<string, string> = {}
  const invalid: number[] = []
  for (const [i, line] of text.split('\n').entries()) {
    if (!line.trim() || line.trim().startsWith('#')) continue
    const m = line.match(/^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)\s*$/)
    if (!m || !NAME_RE.test(m[1]) || PLATFORM_RE.test(m[1])) {
      invalid.push(i + 1)
      continue
    }
    let value = m[2]
    if ((value.startsWith('"') && value.endsWith('"')) || (value.startsWith("'") && value.endsWith("'"))) {
      value = value.slice(1, -1)
    }
    values[m[1]] = value
  }
  return { values, invalid }
}

// Editing invalidates the close action, but the submitted deployment still owns the lock.
function useDraftSave(submit: () => Promise<boolean>, close: () => void) {
  const markDraft = useLatestRequest()
  const saving = useRef(false)
  const save = async () => {
    if (saving.current) return
    saving.current = true
    const unchanged = markDraft()
    try {
      if ((await submit()) && unchanged()) close()
    } finally {
      saving.current = false
    }
  }
  return { markDraft, save }
}

function InlineEditor({
  initialName,
  initialValue,
  lockName,
  taken,
  busy,
  onSave,
  onCancel,
}: {
  initialName?: string
  initialValue?: string
  lockName?: boolean
  /** An Add draft may update only its own last confirmed plain value. */
  taken?: Row[]
  busy: boolean
  onSave: (name: string, value: string) => Promise<boolean>
  onCancel: () => void
}) {
  const [name, setName] = useState(initialName ?? '')
  const [value, setValue] = useState(initialValue ?? '')
  const [confirmed, setConfirmed] = useState<{ name: string; value: string }>()
  const { markDraft, save } = useDraftSave(async () => {
    const saved = await onSave(name, value)
    if (saved && !lockName) setConfirmed({ name, value })
    return saved
  }, onCancel)
  const current = taken?.find((row) => row.name === name)
  const nameError =
    name && !NAME_RE.test(name)
      ? 'Use upper-case letters, digits and _ (like LOG_LEVEL)'
      : name && PLATFORM_RE.test(name)
        ? 'BOXLITE_ names, PORT and DATABASE_URL are reserved for the platform'
        : current && (current.secret || confirmed?.name !== name || confirmed.value !== current.raw)
          ? `${name} already exists: edit it in the list`
          : null
  const blocked = !name || !!nameError || busy || (lockName && value === initialValue)
  const keys = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter' && !blocked) void save()
    if (e.key === 'Escape') onCancel()
  }
  return (
    <div className={`record-row grid ${ENV_GRID} items-center bg-card/60 px-4 py-2`} onChangeCapture={markDraft}>
      <span className="flex flex-col gap-1">
        <input
          autoFocus={!lockName && !initialName}
          disabled={lockName}
          value={name}
          onChange={(e) => setName(e.target.value.toUpperCase().replace(/[^A-Z0-9_]/g, '_'))}
          onKeyDown={keys}
          placeholder="NAME"
          aria-label="Variable name"
          className={cn(TEXT_INPUT, 'h-8 disabled:opacity-70')}
        />
        {nameError && <span className="text-meta text-destructive">{nameError}</span>}
      </span>
      <input
        autoFocus={lockName || !!initialName}
        value={value}
        onChange={(e) => setValue(e.target.value)}
        onKeyDown={keys}
        placeholder="value"
        aria-label="Variable value"
        className={cn(TEXT_INPUT, 'col-span-2 h-8')}
      />
      <span className="record-actions col-span-2 flex justify-end gap-1">
        <ToolButton onClick={onCancel}>Cancel</ToolButton>
        <ToolButton primary loading={busy} disabled={blocked} onClick={save} title="Saves and deploys">
          Save and deploy
        </ToolButton>
      </span>
    </div>
  )
}

function ImportDialog({
  environment,
  existing,
  secrets,
  busy,
  onImport,
  onClose,
}: {
  environment: string
  existing: Record<string, string>
  secrets: string[]
  busy: boolean
  onImport: (values: Record<string, string>) => Promise<boolean>
  onClose: () => void
}) {
  const [text, setText] = useState('')
  const { values, invalid } = parseDotenv(text)
  // What saving would do to each name, so nothing is overwritten unseen.
  const plan = Object.entries(values).map(([name, value]) => ({
    name,
    value,
    effect: secrets.includes(name)
      ? ('replaces a secret' as const)
      : !(name in existing)
        ? ('add' as const)
        : existing[name] === value
          ? ('unchanged' as const)
          : ('update' as const),
    before: existing[name],
  }))
  const changes = Object.fromEntries(plan.filter((p) => p.effect !== 'unchanged').map((p) => [p.name, p.value]))
  const { markDraft, save } = useDraftSave(() => onImport(changes), onClose)
  const count = (effect: string) => plan.filter((p) => p.effect === effect).length
  const adds = count('add')
  const updates = count('update') + count('replaces a secret')
  const label = [adds && `add ${adds}`, updates && `update ${updates}`].filter(Boolean).join(', ')
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className={cn(DIALOG_FRAME, 'max-w-[640px] font-sans text-body')}>
        <DialogHeader>
          <DialogTitle className="font-display text-section font-semibold">Import from .env</DialogTitle>
        </DialogHeader>
        <textarea
          autoFocus
          value={text}
          onChangeCapture={markDraft}
          onChange={(e) => setText(e.target.value)}
          placeholder={'DATABASE_POOL=10\nFEATURE_FLAGS="beta,search"\n# comments are ignored'}
          rows={6}
          spellCheck={false}
          className="resize-none border border-border bg-background p-3 font-mono text-body leading-[1.6] text-foreground outline-none focus:border-foreground/40"
        />
        {plan.length === 0 ? (
          <span className="text-body text-muted-foreground">
            Paste KEY=VALUE lines. You see what changes before saving.
          </span>
        ) : (
          <div className="flex max-h-[220px] flex-col overflow-y-auto text-body">
            {plan.map((p) => (
              <div
                key={p.name}
                className="grid min-h-[32px] grid-cols-[180px_130px_minmax(0,1fr)] items-center gap-x-3 border-b border-border/60"
              >
                <span
                  className={cn('truncate', p.effect === 'unchanged' ? 'text-muted-foreground' : 'text-foreground')}
                >
                  {p.name}
                </span>
                <Tag tone={p.effect === 'add' ? 'good' : p.effect === 'unchanged' ? 'neutral' : 'warn'}>
                  {p.effect === 'add'
                    ? 'Add'
                    : p.effect === 'update'
                      ? 'Update'
                      : p.effect === 'unchanged'
                        ? 'Unchanged'
                        : 'Replaces a secret'}
                </Tag>
                <span className="truncate py-1 text-muted-foreground">
                  {p.effect === 'update' ? `${p.before} → ${p.value}` : p.value || '(empty)'}
                </span>
              </div>
            ))}
          </div>
        )}
        {plan.length > 0 && (
          <span className="text-meta text-muted-foreground">
            Saving starts one deployment of {environment} with these values.
          </span>
        )}
        {invalid.length > 0 && (
          <span className="text-meta text-warning">
            Skipped line {invalid.join(', ')}: not KEY=VALUE, or a name BoxLite sets
          </span>
        )}
        <DialogFooter className="gap-1">
          <FlatButton onClick={onClose}>Cancel</FlatButton>
          <FlatButton variant="primary" disabled={!label} loading={busy} onClick={save}>
            {label ? `${label.charAt(0).toUpperCase() + label.slice(1)} and deploy` : 'Nothing to change'}
          </FlatButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

type SecretInput =
  | { type: 'addSecret'; name: string; value: string }
  | { type: 'referenceSecret'; name: string; from: string }

/** Adds a secret variable: a new value (kept as an App secret, never shown again) or one already stored. */
function SecretDialog({
  appId,
  busy,
  onSave,
  onClose,
}: {
  appId: string
  busy: boolean
  onSave: (input: SecretInput) => Promise<boolean>
  onClose: () => void
}) {
  const { data: stored = [], isLoading, isError, refetch } = useAppSecrets(appId)
  const [mode, setMode] = useState<'new' | 'stored'>('new')
  const [name, setName] = useState('')
  const [value, setValue] = useState('')
  const [from, setFrom] = useState('')
  const chosen = from || stored[0]?.name || ''
  const markValue = useLatestRequest()
  const { markDraft, save } = useDraftSave(async () => {
    const unchanged = markValue()
    const saved = await onSave(
      mode === 'new' ? { type: 'addSecret', name, value } : { type: 'referenceSecret', name, from: chosen },
    )
    if (saved && mode === 'new' && unchanged()) setValue('')
    return saved
  }, onClose)
  const nameOk = NAME_RE.test(name) && !PLATFORM_RE.test(name)
  const blocked = !nameOk || (mode === 'new' ? !value : !stored.some((secret) => secret.name === chosen))
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className={cn(DIALOG_FRAME, 'max-w-[540px] font-sans text-body')} onChangeCapture={markDraft}>
        <DialogHeader>
          <DialogTitle className="font-display text-section font-semibold">Add a secret</DialogTitle>
        </DialogHeader>
        <label className="flex flex-col gap-1.5">
          <span className="text-body text-muted-foreground">Variable name</span>
          <input
            autoFocus
            value={name}
            onChange={(e) => setName(e.target.value.toUpperCase().replace(/[^A-Z0-9_]/g, '_'))}
            placeholder="STRIPE_SECRET_KEY"
            className={cn(TEXT_INPUT, 'h-10')}
          />
        </label>
        <div className="flex">
          {(
            [
              ['new', 'New value'],
              ['stored', 'Stored secret'],
            ] as const
          ).map(([m, label]) => (
            <button
              key={m}
              type="button"
              aria-pressed={mode === m}
              onClick={() => {
                if (mode !== m) markDraft()
                setMode(m)
              }}
              className={cn(
                '-ml-px border border-border px-3 py-1.5 text-meta transition-colors first:ml-0',
                mode === m
                  ? 'relative z-10 border-foreground/45 bg-background font-semibold text-foreground'
                  : 'text-muted-foreground hover:text-foreground',
              )}
            >
              {label}
            </button>
          ))}
        </div>
        {mode === 'new' ? (
          <label className="flex flex-col gap-1.5">
            <span className="text-body text-muted-foreground">Value</span>
            <input
              type="password"
              value={value}
              onChangeCapture={markValue}
              onChange={(e) => setValue(e.target.value)}
              placeholder="Paste the key"
              autoComplete="off"
              className={cn(TEXT_INPUT, 'h-10')}
            />
            <span className="text-meta text-muted-foreground">
              {/* The control plane stores it under the same name (shared secretNameFor). */}
              Kept for this app only{name ? ` as app/${name.toLowerCase().replace(/_/g, '-')}` : ''}. It cannot be
              viewed after saving.
            </span>
          </label>
        ) : (
          <div className="flex flex-col gap-1.5">
            <span className="text-body text-muted-foreground" id="stored-secret-label">
              Secret
            </span>
            {isError && !stored.length ? (
              <span role="alert" className="text-body">
                Couldn’t load stored secrets.{' '}
                <button type="button" className="min-h-8 underline" onClick={() => void refetch()}>
                  Retry
                </button>
              </span>
            ) : stored.length === 0 ? (
              <span className="text-body text-muted-foreground">
                {isLoading ? 'Loading…' : 'Nothing stored yet. Add it as a new value instead.'}
              </span>
            ) : (
              <select
                aria-labelledby="stored-secret-label"
                value={chosen}
                onChange={(e) => setFrom(e.target.value)}
                className={cn(TEXT_INPUT, 'h-10')}
              >
                {stored.map((secret) => (
                  <option key={secret.name} value={secret.name}>
                    {secret.name.startsWith('app/') ? `${secret.name} · this app` : `${secret.name} · organization`}
                  </option>
                ))}
              </select>
            )}
          </div>
        )}
        <span className="text-meta text-muted-foreground">
          The app reads it from its environment as {name || 'the name above'}.
        </span>
        <DialogFooter className="gap-1">
          <FlatButton onClick={onClose}>Cancel</FlatButton>
          <FlatButton variant="primary" disabled={blocked} loading={busy} onClick={save}>
            Save and deploy
          </FlatButton>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function VariablesTab({ app }: { app: AppDetail }) {
  const { canWrite } = useAppsScope()
  const { run, pending } = useAppAction(app.id)
  const [confirm, confirmElement] = useConfirm()
  const [adding, setAdding] = useState(false)
  const [editing, setEditing] = useState<string | null>(null)
  // ?add=NAME (from "Set NAME" on a crashing service): open that variable, then drop the parameter.
  const [params, setParams] = useSearchParams()
  const [prefill, setPrefill] = useState<string | undefined>()
  useEffect(() => {
    const name = params.get('add')
    if (!name) return
    if (app.variables && name in app.variables) setEditing(name)
    else {
      setPrefill(name)
      setAdding(true)
    }
    const next = new URLSearchParams(params)
    next.delete('add')
    setParams(next, { replace: true })
  }, [params, setParams, app.variables])
  // Each opening owns its draft, even when the same dialog reopens during a save.
  const [dialog, setDialog] = useState<{ kind: 'import' | 'secret' } | null>(null)
  const closeDialog = () => setDialog((current) => (current === dialog ? null : current))
  const variables = app.variables
  const configured = variables !== null

  const secrets: Row[] = app.secrets.map((s) => ({
    name: s.name,
    value: `•••••• from ${s.from}`,
    kind: s.present ? 'Secret · in the environment' : `Secret · ${s.from} no longer exists`,
    usedBy: s.usedBy.join(', ') || '—',
    secret: true,
    missing: !s.present,
  }))
  const live = app.liveVariables
  const plain: Row[] = Object.entries(variables ?? {}).map(([name, value]) => ({
    name,
    value,
    raw: value,
    kind: 'Plain value',
    usedBy: 'All services',
    secret: false,
    pending: !!app.activeRelease && live !== null && live[name] !== value,
  }))
  // Removed in the saved configuration but still set in the release serving now.
  const removed = Object.keys(live ?? {}).filter((name) => app.activeRelease && !(name in (variables ?? {})))
  const rows = [...secrets, ...plain]

  const save = (name: string, value: string) => {
    const existed = name in (variables ?? {})
    return run(
      { type: 'setVariable', name, value },
      (next) => `${name} ${existed ? 'changed' : 'added'}${deployingNote(next)}`,
      { key: `set:${name}` },
    )
  }

  const remove = async (row: Row) => {
    const ok = await confirm({
      title: `Remove ${row.name} from ${app.environment}?`,
      body: <>A deployment restarts the services without it.</>,
      confirmLabel: 'Remove and deploy',
      danger: true,
    })
    if (!ok) return
    void run(
      row.secret ? { type: 'removeSecret', name: row.name } : { type: 'removeVariable', name: row.name },
      (next) => `${row.name} removed${deployingNote(next)}`,
      { key: `remove:${row.name}` },
    )
  }

  return (
    <Screen
      title="Variables"
      actions={
        configured ? (
          <>
            <CopyFrom app={app} />
            <ToolButton requiresWrite onClick={() => setDialog({ kind: 'import' })}>
              Import .env
            </ToolButton>
            <ToolButton requiresWrite onClick={() => setDialog({ kind: 'secret' })}>
              Add a secret
            </ToolButton>
            <ToolButton requiresWrite primary onClick={() => setAdding(true)} disabled={adding}>
              Add variable
            </ToolButton>
          </>
        ) : undefined
      }
    >
      {!configured ? (
        <AgentEmptyState
          title="No settings added yet"
          description="Manage the settings and connections your app needs."
          prompt="Help me manage my app’s settings and service connections in one place, without editing code."
        />
      ) : (
        <>
          <p className="pb-4 font-sans text-body text-muted-foreground">
            Secrets stay in your org&apos;s secret store and are never shown. Saving restarts the services with the new
            values; no rebuild.
          </p>
          {removed.length > 0 && (
            <p className="pb-3 font-sans text-meta text-warning">
              {removed.join(', ')} {removed.length === 1 ? 'is' : 'are'} removed; the release serving now still has{' '}
              {removed.length === 1 ? 'it' : 'them'} until {app.deploying?.id ?? 'the next deployment'} is live.
            </p>
          )}
          <GridHeader
            className="record-head"
            grid={ENV_GRID}
            columns={['Name', 'Value', 'How it reaches the app', 'Used by', '']}
          />
          {adding && (
            <InlineEditor
              initialName={prefill}
              taken={rows}
              busy={pending.some((key) => key.startsWith('set:'))}
              onSave={save}
              onCancel={() => {
                setAdding(false)
                setPrefill(undefined)
              }}
            />
          )}
          {rows.length === 0 && !adding ? (
            <EmptyNote title="Nothing set">
              Add a value, paste a .env, or reference a secret from the org store.
            </EmptyNote>
          ) : (
            rows.map((row) =>
              editing === row.name ? (
                <InlineEditor
                  key={row.name}
                  initialName={row.name}
                  initialValue={row.raw}
                  lockName
                  busy={pending.includes(`set:${row.name}`)}
                  onSave={save}
                  onCancel={() => setEditing(null)}
                />
              ) : (
                <GridRow
                  key={row.name}
                  grid={ENV_GRID}
                  onClick={!canWrite || row.secret ? undefined : () => setEditing(row.name)}
                  className={cn('record-row', pending.includes(`remove:${row.name}`) && 'opacity-40')}
                >
                  <span className="flex min-w-0 items-center gap-2">
                    <span className="truncate font-semibold text-foreground">{row.name}</span>
                    {row.missing && <Tag tone="bad">Missing</Tag>}
                    {row.pending && (
                      <span
                        title={
                          app.deploying
                            ? `Takes effect when ${app.deploying.id} is live`
                            : 'Not in the live release yet'
                        }
                      >
                        <Tag tone="warn">{app.deploying ? `Pending · ${app.deploying.id}` : 'Not live'}</Tag>
                      </span>
                    )}
                  </span>
                  <span
                    data-field="Value"
                    className="truncate text-foreground"
                    title={row.secret ? undefined : 'Click to edit'}
                  >
                    {row.value}
                  </span>
                  <span
                    data-field="Source"
                    className={cn('truncate', row.missing ? 'text-destructive' : 'text-muted-foreground')}
                  >
                    {row.kind}
                  </span>
                  <span data-field="Used by" className="truncate text-muted-foreground">
                    {row.usedBy}
                  </span>
                  <span className="record-actions" onClick={(e) => e.stopPropagation()}>
                    <HoverActions>
                      {!row.secret && (
                        <ToolButton requiresWrite onClick={() => setEditing(row.name)}>
                          Edit
                        </ToolButton>
                      )}
                      <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                          <MoreButton aria-label={`Actions for ${row.name}`} />
                        </DropdownMenuTrigger>
                        <DropdownMenuContent align="end" className="min-w-[10rem] font-sans">
                          <DropdownMenuItem
                            variant="destructive"
                            className="cursor-pointer"
                            onClick={() => void remove(row)}
                          >
                            Remove
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    </HoverActions>
                  </span>
                </GridRow>
              ),
            )
          )}
        </>
      )}

      <div className="pt-10">
        <SectionTitle title="Set by BoxLite" />
      </div>
      <GridHeader className="record-head" grid={ENV_GRID} columns={['Name', 'Value', 'Source', '', '']} />
      {app.platformVariables.map((row) => (
        <GridRow key={row.name} grid={ENV_GRID} className="record-row">
          <span className="truncate font-semibold text-foreground">{row.name}</span>
          <span data-field="Value" className="truncate text-muted-foreground" title={row.value}>
            {row.value}
          </span>
          <span data-field="Source" className="truncate text-muted-foreground">
            {row.kind}
          </span>
          <span />
          <span />
        </GridRow>
      ))}

      {dialog?.kind === 'import' && (
        <ImportDialog
          environment={app.environment}
          existing={variables ?? {}}
          secrets={app.secrets.map((secret) => secret.name)}
          busy={pending.includes('importVariables')}
          onClose={closeDialog}
          onImport={(values) => {
            const n = Object.keys(values).length
            return run(
              { type: 'importVariables', values },
              (next) => `Imported ${n} ${n === 1 ? 'variable' : 'variables'}${deployingNote(next)}`,
            )
          }}
        />
      )}
      {dialog?.kind === 'secret' && (
        <SecretDialog
          appId={app.id}
          busy={pending.includes('secret')}
          onClose={closeDialog}
          onSave={(input) =>
            run(
              input,
              (next) =>
                input.type === 'addSecret'
                  ? `${input.name} saved${deployingNote(next)}`
                  : `${input.name} references ${input.from}${deployingNote(next)}`,
              { key: 'secret' },
            )
          }
        />
      )}
      {confirmElement}
    </Screen>
  )
}

function CopyFrom({ app }: { app: AppDetail }) {
  const { canWrite } = useAppsScope()
  const { data: envs = [] } = useAppEnvironments(app.id)
  const mutation = useAppMutation()
  const [confirm, confirmElement] = useConfirm()
  const others = envs.filter((e) => e.name !== app.environment)
  if (others.length === 0) return null
  const copy = async (from: string) => {
    const ok = await confirm({
      title: `Copy variables from ${from}?`,
      body: (
        <>
          {app.environment}&apos;s plain values and secret references are replaced with {from}&apos;s, in one deployment
          of {app.environment}. Secret values themselves stay in the org store.
        </>
      ),
      confirmLabel: `Copy from ${from} and deploy`,
    })
    if (!ok) return
    try {
      const next = await mutation.mutateAsync({ kind: 'copyVariables', appId: app.id, from })
      toast.success(`Copied from ${from}${deployingNote(next)}`)
    } catch (error) {
      handleApiError(error, 'Failed to copy variables')
    }
  }
  return (
    <>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <button
            type="button"
            className="inline-flex h-[28px] items-center gap-1.5 whitespace-nowrap border border-border px-[10px] font-sans text-meta text-muted-foreground outline-none transition-colors hover:border-brand hover:text-foreground focus-visible:ring-2 focus-visible:ring-brand/35 data-[state=open]:border-brand data-[state=open]:text-foreground"
          >
            Copy from <ChevronDown className="size-3.5" />
          </button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-[12rem] font-sans">
          {others.map((env) => (
            <DropdownMenuItem
              disabled={!canWrite}
              key={env.name}
              className="cursor-pointer"
              onClick={() => void copy(env.name)}
            >
              {env.name}
            </DropdownMenuItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>
      {confirmElement}
    </>
  )
}
