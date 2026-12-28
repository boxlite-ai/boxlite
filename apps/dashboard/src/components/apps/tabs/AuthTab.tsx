import { AgentEmptyState } from '../AgentEmptyState'
import { AppDownload } from '@/lib/apps/download'
/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Dialog, DialogContent, DialogHeader, DialogTitle } from '@/components/ui/dialog'
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu'
import { ArrowUpRight, Settings } from '@/components/ui/icon'
import { Spinner } from '@/components/ui/spinner'
import { useEndUserAction } from '@/hooks/mutations/useAppMutations'
import { useAppAuth } from '@/hooks/queries/useAppsQuery'
import { errorText, useAppsScope } from '@/lib/apps/client'
import { capitalize, relTime, VISIBILITY_GLYPH, VISIBILITY_LABEL } from '@/lib/apps/format'
import type { AppAuthStatus, AppDetail, AppEndUser, AppSignInMethod } from '@/lib/apps/types'
import { handleApiError } from '@/lib/error-handling'
import { cn } from '@/lib/utils'
import { useState, type ReactNode } from 'react'
import { useSearchParams } from 'react-router-dom'
import { toast } from 'sonner'
import { EmailSenderDialog } from '../EmailSenderDialog'
import { OAuthClientDialog } from '../OAuthClientDialog'
import { ProviderLogo } from '../ProviderLogo'
import { copyText, DIALOG_FRAME, EmptyNote, GridHeader, GridRow, HoverActions, MoreButton, SearchField } from '../spec'
import { Screen, ToolButton, Workbench } from '../SubNav'
import { Tag } from '../viz'

// Sign-in of this environment, laid out as the approved mock: a rail of Users,
// Sign-in methods, one screen on the right. What the control
// plane runs is shown as it is: the methods are BoxLite's own OAuth apps, which
// the app's boxlite.toml turns on, so adding a method or changing settings is the
// agent's job and the console offers instructions for it rather than switches.

type Section = 'users' | 'methods'
const SECTIONS: Section[] = ['users', 'methods']

const USER_GRID = 'grid-cols-[1.8fr_0.8fr_1fr_1fr_0.6fr_120px] gap-x-3'
const PROVIDER_LABEL: Record<string, string> = {
  github: 'GitHub',
  google: 'Google',
  microsoft: 'Microsoft',
  apple: 'Apple',
  x: 'X',
  facebook: 'Facebook',
  email: 'Email code',
}
const providerLabel = (provider: string) => PROVIDER_LABEL[provider] ?? capitalize(provider)

/** `/api/*` → `/api/…`: the pages behind sign-in, said without glob syntax. */
const pathWords = (glob: string) => glob.replace(/\/\*$/, '/…').replace(/\*/g, '…')

/** The methods that put people through: listed in this environment's sign-in and set up by BoxLite. */
const working = (status: AppAuthStatus) => status.methods.filter((m) => m.declared && m.status === 'ready')
/** How many ways in work, email code included. */
const workingCount = (status: AppAuthStatus) =>
  working(status).length + (status.providers.includes('email') && status.emailSender?.configured ? 1 : 0)

/** Adding a method BoxLite already runs: one line in [auth] and a deploy. */
const addMethodPrompt = (app: AppDetail, status: AppAuthStatus, provider: string) =>
  [
    `Add ${providerLabel(provider)} sign-in to the BoxLite app "${app.name}" (environment ${app.environment}).`,
    `In boxlite.toml set [auth] providers = [${[...status.providers, provider].map((p) => `"${p}"`).join(', ')}], then run \`boxlite app deploy\`.`,
  ].join('\n')

function GearButton({ onClick }: { onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      title="Auth settings"
      aria-label="Auth settings"
      className="inline-flex size-[28px] items-center justify-center border border-border text-muted-foreground transition-colors hover:border-brand hover:text-foreground"
    >
      <Settings className="size-[13px]" />
    </button>
  )
}

const LINK_BUTTON =
  'inline-flex h-[28px] items-center gap-1.5 whitespace-nowrap border border-border px-[10px] font-sans text-meta text-muted-foreground outline-none transition-colors hover:border-brand hover:text-foreground focus-visible:ring-2 focus-visible:ring-brand/35'

function UserActions({ app, user }: { app: AppDetail; user: AppEndUser }) {
  const { canWrite } = useAppsScope()
  const action = useEndUserAction()
  const [busy, setBusy] = useState<string | null>(null)
  const who = user.email ?? user.name ?? user.id
  const run = async (op: 'signout' | 'block' | 'unblock', success: string, undo?: 'block' | 'unblock') => {
    setBusy(op)
    try {
      await action.mutateAsync({ appId: app.id, userId: user.id, op })
      toast.success(success, undo && { action: { label: 'Undo', onClick: () => void run(undo, `${who} restored`) } })
    } catch (error) {
      handleApiError(error, 'That did not work')
    } finally {
      setBusy(null)
    }
  }
  const sessions = `${user.sessions} ${user.sessions === 1 ? 'session' : 'sessions'}`
  return (
    <HoverActions className="record-actions">
      {user.blocked ? (
        <ToolButton
          requiresWrite
          loading={busy === 'unblock'}
          onClick={() => void run('unblock', `${who} can sign in again`)}
        >
          Unblock
        </ToolButton>
      ) : (
        user.sessions > 0 && (
          <ToolButton
            requiresWrite
            title="Sign this user out everywhere"
            loading={busy === 'signout'}
            onClick={() => void run('signout', `${who} is signed out everywhere`)}
          >
            Sign out
          </ToolButton>
        )
      )}
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <MoreButton />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-[12rem] font-sans">
          {user.blocked ? (
            <DropdownMenuItem
              disabled={!canWrite}
              className="cursor-pointer"
              onClick={() => void run('unblock', `${who} can sign in again`, 'block')}
            >
              Unblock
            </DropdownMenuItem>
          ) : (
            <DropdownMenuItem
              disabled={!canWrite}
              className="cursor-pointer text-destructive focus:text-destructive"
              onClick={() =>
                void run('block', `${who} blocked${user.sessions ? ` · ${sessions} ended` : ''}`, 'unblock')
              }
            >
              Block and sign out
            </DropdownMenuItem>
          )}
        </DropdownMenuContent>
      </DropdownMenu>
    </HoverActions>
  )
}

function Users({
  app,
  users,
  loading,
  error,
  onSettings,
  onOpenLog,
}: {
  app: AppDetail
  users: AppEndUser[]
  loading: boolean
  error: unknown
  onSettings: () => void
  onOpenLog: () => void
}) {
  const [search, setSearch] = useState('')
  const needle = search.toLowerCase()
  const shown = users.filter((u) => !needle || `${u.email ?? ''} ${u.name ?? ''}`.toLowerCase().includes(needle))
  return (
    <Screen
      title="Users"
      actions={
        <>
          <ToolButton onClick={onOpenLog} title="Sign-ins, sign-outs and refusals in Logs">
            Auth log
          </ToolButton>
          {users.length > 0 ? (
            <AppDownload
              path={`/apps/${encodeURIComponent(app.id)}/users.csv?env=${encodeURIComponent(app.environment)}`}
              className={LINK_BUTTON}
            >
              Export CSV
            </AppDownload>
          ) : (
            <ToolButton disabled>Export CSV</ToolButton>
          )}
          <GearButton onClick={onSettings} />
        </>
      }
    >
      <div className="flex items-center gap-2 pb-3">
        <SearchField value={search} onChange={setSearch} placeholder="Filter users…" />
      </div>
      {error ? (
        <EmptyNote title="Users could not be read">{errorText(error)}</EmptyNote>
      ) : loading ? (
        <div className="flex items-center gap-2 py-8 text-body text-muted-foreground">
          <Spinner className="size-4" /> Loading users…
        </div>
      ) : shown.length === 0 ? (
        <EmptyNote title={users.length === 0 ? 'Nobody has signed in yet' : 'No user matches'} />
      ) : (
        <>
          <GridHeader
            className="record-head"
            grid={USER_GRID}
            columns={['Email', 'Provider', 'First seen', 'Last seen', 'Sessions', '']}
          />
          {shown.map((user) => (
            <GridRow key={user.id} grid={USER_GRID} className="record-row">
              <span className="flex min-w-0 items-center gap-3">
                <span
                  className={cn('truncate', user.blocked ? 'text-muted-foreground line-through' : 'text-foreground')}
                  title={user.name ?? undefined}
                >
                  {user.email ?? user.name ?? user.id}
                </span>
                {user.blocked && <Tag tone="bad">Blocked</Tag>}
              </span>
              <span data-field="Provider" className="text-muted-foreground">
                <span className="inline-flex items-center gap-2">
                  <ProviderLogo provider={user.provider} size={13} />
                  {user.provider}
                </span>
              </span>
              <span data-field="First seen" className="text-muted-foreground">
                {user.firstSeen ? relTime(user.firstSeen) : '—'}
              </span>
              <span data-field="Last seen" className="text-muted-foreground">
                {user.lastSeen ? relTime(user.lastSeen) : '—'}
              </span>
              <span data-field="Sessions" className="tabular-nums text-muted-foreground">
                {user.sessions}
              </span>
              <UserActions app={app} user={user} />
            </GridRow>
          ))}
        </>
      )}
    </Screen>
  )
}

function MethodMenu({
  items,
  onEdit,
  editLabel = 'Edit OAuth app…',
}: {
  items: { label: string; text: string; done: string }[]
  onEdit: () => void
  editLabel?: string
}) {
  const { canWrite } = useAppsScope()
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <MoreButton />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-[14rem] font-sans">
        <DropdownMenuItem disabled={!canWrite} className="cursor-pointer" onClick={onEdit}>
          {editLabel}
        </DropdownMenuItem>
        {items.map((item) => (
          <DropdownMenuItem
            key={item.label}
            className="cursor-pointer"
            onClick={() => {
              copyText(item.text)
              toast.success(item.done)
            }}
          >
            {item.label}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

function SignInMethodRow({
  provider,
  onEdit,
  detail,
  active,
  children,
}: {
  provider: string
  onEdit: () => void
  detail: ReactNode
  active: boolean
  children: ReactNode
}) {
  return (
    <div className="flex min-h-14 items-center gap-2 border-b border-border/60 px-2 py-1.5 hover:bg-card/50">
      <button
        type="button"
        data-testid={`method-${provider}`}
        onClick={onEdit}
        className="flex min-h-11 min-w-0 flex-1 flex-wrap items-center gap-x-3 gap-y-1 rounded-control text-left focus-visible:ring-2 focus-visible:ring-ring"
      >
        <span className={cn('flex items-center gap-3 font-semibold', !active && 'text-muted-foreground')}>
          <ProviderLogo provider={provider} />
          {providerLabel(provider)}
        </span>
        <span className="flex min-w-0 flex-1 basis-full flex-wrap items-center gap-2 break-words text-meta text-muted-foreground sm:basis-auto">
          {detail}
        </span>
      </button>
      {children}
    </div>
  )
}

function MethodRow({
  app,
  status,
  method,
  onEdit,
}: {
  app: AppDetail
  status: AppAuthStatus
  method: AppSignInMethod
  onEdit: () => void
}) {
  const label = providerLabel(method.provider)
  const copyUri = { label: 'Copy redirect URI', text: method.redirectUri, done: `${label} redirect URI copied` }
  const ready = method.status === 'ready'
  const keys = method.keys === 'own' ? 'Your OAuth app' : 'BoxLite-managed'
  const detail = ready ? (
    <>
      {!method.declared && <span>Ready, but not on this app&apos;s sign-in page</span>}
      <Tag tone={method.declared ? 'good' : 'neutral'}>{keys} · ready</Tag>
    </>
  ) : (
    <>Needs your own {label} OAuth app.</>
  )
  return (
    <SignInMethodRow provider={method.provider} active={ready && method.declared} onEdit={onEdit} detail={detail}>
      {!ready && (
        <ToolButton requiresWrite onClick={onEdit}>
          Set up
        </ToolButton>
      )}
      <MethodMenu
        onEdit={onEdit}
        items={
          !ready || method.declared
            ? [copyUri]
            : [
                {
                  label: 'Copy instructions for your agent',
                  text: addMethodPrompt(app, status, method.provider),
                  done: 'Instructions copied. Paste them to your agent.',
                },
                copyUri,
              ]
        }
      />
    </SignInMethodRow>
  )
}

/** Email code sign-in: ready once the App has its own mail sender (SMTP), whatever BoxLite runs. */
function EmailRow({ app, status, onEdit }: { app: AppDetail; status: AppAuthStatus; onEdit: () => void }) {
  const sender = status.emailSender
  const declared = status.providers.includes('email')
  if (!sender?.configured) {
    return (
      <SignInMethodRow
        provider="email"
        active={false}
        onEdit={onEdit}
        detail={
          declared ? 'On the sign-in page, but needs your mail sender to send codes.' : 'Needs your mail sender (SMTP).'
        }
      >
        <ToolButton requiresWrite primary={declared} onClick={onEdit}>
          Set up
        </ToolButton>
      </SignInMethodRow>
    )
  }
  return (
    <SignInMethodRow
      provider="email"
      active={declared}
      onEdit={onEdit}
      detail={
        <>
          <span className="break-all">
            {declared ? `from ${sender.from}` : "Ready, but not on this app's sign-in page"}
          </span>
          <Tag tone={declared ? 'good' : 'neutral'}>Your mail sender · ready</Tag>
        </>
      }
    >
      <MethodMenu
        onEdit={onEdit}
        editLabel="Edit mail sender…"
        items={
          declared
            ? []
            : [
                {
                  label: 'Copy instructions for your agent',
                  text: addMethodPrompt(app, status, 'email'),
                  done: 'Instructions copied. Paste them to your agent.',
                },
              ]
        }
      />
    </SignInMethodRow>
  )
}

function SignInOff() {
  return (
    <AgentEmptyState
      title="Sign-in is off"
      description="Let your app recognize the people who use it."
      prompt="Let people sign in and out of my app, and recognize them when they return."
    />
  )
}

function Methods({ app, status, onSettings }: { app: AppDetail; status: AppAuthStatus; onSettings: () => void }) {
  const [editing, setEditing] = useState<AppSignInMethod | null>(null)
  const [editingEmail, setEditingEmail] = useState(false)
  // Working methods first, then ones BoxLite runs that this app does not use, then the unconfigured ones.
  const rank = (m: AppSignInMethod) => (m.status !== 'ready' ? 2 : m.declared ? 0 : 1)
  const methods = [...status.methods].sort((a, b) => rank(a) - rank(b))
  return (
    <Screen
      title="Sign-in methods"
      actions={
        <>
          {status.enforced && status.loginUrl && (
            <a href={status.loginUrl} target="_blank" rel="noreferrer" className={LINK_BUTTON}>
              Test login <ArrowUpRight className="size-3.5" />
            </a>
          )}
          <GearButton onClick={onSettings} />
        </>
      }
    >
      {/* Off: say so first; the methods below can still be prepared before turning sign-in on. */}
      {!status.declared && <SignInOff />}
      <div className="border-t border-border/60">
        {methods.map((method) => (
          <MethodRow
            key={method.provider}
            app={app}
            status={status}
            method={method}
            onEdit={() => setEditing(method)}
          />
        ))}
        {status.emailSender && <EmailRow app={app} status={status} onEdit={() => setEditingEmail(true)} />}
      </div>
      {editing && <OAuthClientDialog app={app} method={editing} onClose={() => setEditing(null)} />}
      {editingEmail && status.emailSender && (
        <EmailSenderDialog app={app} sender={status.emailSender} onClose={() => setEditingEmail(false)} />
      )}
    </Screen>
  )
}

function SettingRow({ label, hint, children }: { label: string; hint?: ReactNode; children: ReactNode }) {
  return (
    <div className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-6 border-b border-border/60 py-3 last:border-b-0">
      <div className="min-w-0">
        <div className="text-foreground">{label}</div>
        {hint && <div className="text-meta text-muted-foreground">{hint}</div>}
      </div>
      <div className="flex items-center gap-2 text-right">{children}</div>
    </div>
  )
}

/** What applies to every method. Only what the control plane runs; it is all read-only here. */
function AuthSettingsDialog({ app, status, onClose }: { app: AppDetail; status: AppAuthStatus; onClose: () => void }) {
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent
        onOpenAutoFocus={(e) => e.preventDefault()}
        className={cn(DIALOG_FRAME, 'max-w-[600px] font-sans text-body')}
      >
        <DialogHeader>
          <DialogTitle className="font-display text-section font-semibold">Auth settings</DialogTitle>
        </DialogHeader>
        <div className="flex flex-col pb-5">
          <SettingRow label="Who can open the app" hint="Set from the access menu in the app header.">
            <span>
              {VISIBILITY_GLYPH[app.visibility]} {VISIBILITY_LABEL[app.visibility]}
            </span>
          </SettingRow>
          <SettingRow
            label="Where visitors must sign in"
            hint={
              status.protect.length
                ? 'Visitors must sign in to open these; the rest of the app stays open.'
                : 'No page requires it; the app sends people to the sign-in page itself.'
            }
          >
            <span className="max-w-[220px] truncate">
              {status.protect.length ? status.protect.map(pathWords).join(', ') : 'Nowhere'}
            </span>
          </SettingRow>
          <SettingRow label="Session length" hint="Each visit extends it, up to 30 days in all.">
            <span>7 days after the last visit</span>
          </SettingRow>
        </div>
      </DialogContent>
    </Dialog>
  )
}

export function AuthTab({ app }: { app: AppDetail }) {
  const { data, isLoading, error } = useAppAuth(app.id)
  const [searchParams, setSearchParams] = useSearchParams()
  const [settingsOpen, setSettingsOpen] = useState(false)
  const status = data?.status ?? app.auth
  const users = data?.users ?? []
  const off = !status.declared
  const userCount = data ? users.length : status.users

  // Default to users once someone has signed in; until then the methods are what matter.
  const asked = searchParams.get('section') as Section | null
  const fallback: Section = userCount > 0 ? 'users' : 'methods'
  const askedOk = asked && SECTIONS.includes(asked) && !(off && asked !== 'methods' && userCount === 0)
  const current: Section = askedOk ? asked : fallback

  const go = (params: Record<string, string>) => {
    const next = new URLSearchParams(searchParams)
    next.delete('section')
    next.delete('source')
    for (const [key, value] of Object.entries(params)) next.set(key, value)
    setSearchParams(next)
  }
  const openSettings = () => setSettingsOpen(true)

  return (
    <Workbench<Section>
      items={[
        { id: 'users', label: 'Users', count: userCount, disabled: off && userCount === 0 },
        { id: 'methods', label: 'Sign-in methods', count: off ? 'off' : workingCount(status) },
      ]}
      value={current}
      onChange={(section) => go({ tab: 'auth', section })}
    >
      {current === 'users' ? (
        <Users
          app={app}
          users={users}
          loading={isLoading}
          error={error}
          onSettings={openSettings}
          onOpenLog={() => go({ tab: 'logs', section: 'runtime', source: 'auth' })}
        />
      ) : (
        <Methods app={app} status={status} onSettings={openSettings} />
      )}
      {settingsOpen && <AuthSettingsDialog app={app} status={status} onClose={() => setSettingsOpen(false)} />}
    </Workbench>
  )
}
