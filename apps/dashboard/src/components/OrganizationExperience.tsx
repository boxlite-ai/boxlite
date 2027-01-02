/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */
import LoadingFallback from './LoadingFallback'
import { useEffect, useId, useRef, useState, useSyncExternalStore, type ReactNode } from 'react'
import { matchPath, useLocation } from 'react-router-dom'
import { useAuth } from 'react-oidc-context'
import { AccountEntryLayout } from '@/components/SetupLayout'
import { useOrganizations } from '@/hooks/useOrganizations'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip'
import { Building2, Check, ChevronDown, Loader2 } from '@/components/ui/icon'
import { useApi } from '@/hooks/useApi'
import {
  readOrganizationSession,
  readPreferredOrganization,
  saveOrganizationSession,
  ORGANIZATION_SESSION_EVENT,
  organizationSwitchPath,
} from '@/lib/organization-session'
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogAction,
  AlertDialogCancel,
} from '@/components/ui/alert-dialog'
import { RoutePath } from '@/enums/RoutePath'
import { accountSwitchPath } from '@/lib/auth-session'
function OrganizationChoices({
  onComplete,
  currentId,
  onBusyChange,
  leavesPage,
}: {
  onComplete: () => void
  currentId?: string
  onBusyChange?: (busy: boolean) => void
  leavesPage?: boolean
}) {
  const choosing = !currentId
  const { organizations } = useOrganizations()
  const { organizationsApi } = useApi()
  const { user } = useAuth()
  const [confirmId, setConfirmId] = useState<string | null>(null)
  const [search, setSearch] = useState('')
  const [pending, setPending] = useState<string | null>(null)
  const [error, setError] = useState('')
  const lock = useRef(false)
  const alive = useRef(true)
  useEffect(() => {
    alive.current = true
    return () => {
      alive.current = false
    }
  }, [])
  const filtered = organizations.filter((org) => `${org.name} ${org.id}`.toLowerCase().includes(search.toLowerCase()))
  async function select(id: string) {
    if (lock.current) return
    if (currentId === id) return
    lock.current = true
    onBusyChange?.(true)
    setPending(id)
    setError('')
    try {
      const members = (await organizationsApi.listOrganizationMembers(id)).data
      if (!alive.current) return
      if (!user || !members.some((member) => member.userId === user.profile.sub)) throw new Error('Access denied')
      saveOrganizationSession(user.profile.sub, id)
      onComplete()
    } catch {
      setError('We could not open this organization. Check your connection and allow site storage, then try again.')
    } finally {
      lock.current = false
      onBusyChange?.(false)
      setPending(null)
    }
  }
  return (
    <div
      className="space-y-3"
      onKeyDown={(event) => {
        if (!['ArrowDown', 'ArrowUp'].includes(event.key)) return
        const buttons = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>('button:not(:disabled)'))
        if (!buttons.length) return
        event.preventDefault()
        const index = buttons.indexOf(document.activeElement as HTMLButtonElement)
        const next =
          index < 0
            ? event.key === 'ArrowDown'
              ? 0
              : buttons.length - 1
            : (index + (event.key === 'ArrowDown' ? 1 : -1) + buttons.length) % buttons.length
        buttons[next].focus()
      }}
    >
      {organizations.length > 5 && (
        <Input
          aria-label="Search organizations"
          placeholder="Search organizations…"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          disabled={Boolean(pending)}
        />
      )}
      <div className="max-h-[45vh] overflow-y-auto">
        {filtered.map((org) => (
          <button
            type="button"
            key={org.id}
            onClick={() => {
              if (org.id === currentId) return
              if (!choosing && leavesPage) setConfirmId(org.id)
              else void select(org.id)
            }}
            aria-current={currentId === org.id ? 'true' : undefined}
            disabled={Boolean(pending)}
            className="grid min-h-11 w-full grid-cols-[1rem_minmax(0,1fr)_auto] items-center gap-x-2 rounded-control px-2 py-2 text-left hover:bg-control-hover focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring aria-[current=true]:bg-selection disabled:opacity-60"
          >
            <Building2 className="size-4 text-muted-foreground" />
            <span className="text-body font-medium [overflow-wrap:anywhere]">{org.name}</span>
            <span className="col-span-2 col-start-2 row-start-2 break-all font-mono text-meta leading-4 text-muted-foreground">
              {org.id}
            </span>
            <span className="col-start-3 row-start-1 flex items-center gap-2">
              {org.isDefaultForAuthenticatedUser && <span className="text-meta text-muted-foreground">Default</span>}
              {pending === org.id ? (
                <Loader2 className="size-4 animate-spin" />
              ) : currentId === org.id ? (
                <Check className="size-4 text-primary" />
              ) : null}
            </span>
          </button>
        ))}
      </div>
      {!filtered.length && <p className="py-6 text-body text-muted-foreground">No organizations match your search.</p>}
      {pending && (
        <p role="status" className="text-body text-muted-foreground">
          Opening organization…
        </p>
      )}
      <AlertDialog
        open={Boolean(confirmId)}
        onOpenChange={(open) => {
          if (!open) setConfirmId(null)
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Switch organization?</AlertDialogTitle>
            <AlertDialogDescription>
              Any unsaved changes on this page will be discarded. Console terminal connections will close; running Boxes
              will keep running.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Stay here</AlertDialogCancel>
            <AlertDialogAction
              onClick={() => {
                if (confirmId) void select(confirmId)
              }}
            >
              Switch organization
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      {error && (
        <p role="alert" className="text-body text-destructive">
          {error}
        </p>
      )}
    </div>
  )
}
function subscribeSelection(listener: () => void) {
  window.addEventListener(ORGANIZATION_SESSION_EVENT, listener)
  return () => window.removeEventListener(ORGANIZATION_SESSION_EVENT, listener)
}

export function OrganizationGate({ children }: { children: ReactNode }) {
  const { organizations } = useOrganizations()
  const { user } = useAuth()
  const { pathname } = useLocation()
  const selectedId = useSyncExternalStore(subscribeSelection, () => readOrganizationSession(user?.profile.sub))
  const bypass = pathname === RoutePath.USER_INVITATIONS || matchPath(RoutePath.EMAIL_VERIFY, pathname)
  const { organizationsApi } = useApi()
  const userId = user?.profile.sub
  const preferredId = readPreferredOrganization(userId)
  const restoreId =
    !bypass && !selectedId && organizations.length > 1 && organizations.some((org) => org.id === preferredId)
      ? preferredId
      : null
  const restoreKey = JSON.stringify([userId, restoreId])
  const [attempted, setAttempted] = useState<string | null>(null)
  useEffect(() => {
    if (!userId || !restoreId || attempted === restoreKey) return
    let active = true
    void organizationsApi
      .listOrganizationMembers(restoreId)
      .then(({ data }) => {
        if (!active || !data.some((member) => member.userId === userId)) return
        saveOrganizationSession(userId, restoreId)
        window.dispatchEvent(new Event(ORGANIZATION_SESSION_EVENT))
      })
      .catch(() => {
        // The chooser remains available when remembered access cannot be confirmed.
      })
      .finally(() => {
        if (active) setAttempted(restoreKey)
      })
    return () => {
      active = false
    }
  }, [userId, restoreId, restoreKey, attempted, organizationsApi])
  if (restoreId && attempted !== restoreKey) return <LoadingFallback />
  if (bypass || organizations.length === 1 || organizations.some((org) => org.id === selectedId)) return children
  return (
    <AccountEntryLayout
      size="compact"
      identity={<span className="truncate text-body text-muted-foreground">{user?.profile.email}</span>}
      title={organizations.length ? 'Choose an organization' : 'No organizations yet'}
      description={
        organizations.length
          ? undefined
          : 'You have not joined an organization. Open your invitation link, or refresh after joining.'
      }
    >
      {organizations.length ? (
        <OrganizationChoices onComplete={() => window.dispatchEvent(new Event(ORGANIZATION_SESSION_EVENT))} />
      ) : (
        <Button variant="outline" onClick={() => window.location.reload()}>
          Refresh
        </Button>
      )}
      <div className="mt-6 flex justify-between text-meta text-muted-foreground">
        <span>{organizations.length} organizations</span>
        <Button
          variant="ghost"
          size="sm"
          onClick={() => window.location.assign(accountSwitchPath(window.location.pathname + window.location.search))}
        >
          Use another account
        </Button>
      </div>
    </AccountEntryLayout>
  )
}

export function OrganizationSwitcher() {
  const { selectedOrganization } = useSelectedOrganization()
  const { organizations } = useOrganizations()
  const { pathname, search } = useLocation()
  const destination = organizationSwitchPath(pathname, search)
  const [showId, setShowId] = useState(false)
  const [open, setOpen] = useState(false)
  const [busy, setBusy] = useState(false)
  const titleId = useId()
  if (!selectedOrganization) return null
  return (
    <div className="workspace-organization">
      {organizations.length < 2 ? (
        <Tooltip open={showId} onOpenChange={setShowId}>
          <TooltipTrigger
            type="button"
            aria-label={`Organization ID for ${selectedOrganization.name}`}
            className="h-6 max-w-full truncate rounded-control text-meta font-medium focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
            onClick={(event) => {
              // Radix dismisses on click, but touch users cannot hover to reveal the ID.
              event.preventDefault()
              setShowId(true)
            }}
          >
            {selectedOrganization.name}
          </TooltipTrigger>
          <TooltipContent
            align="start"
            collisionPadding={8}
            className="max-w-[min(20rem,90vw)] [overflow-wrap:anywhere]"
          >
            {selectedOrganization.name}
            <span className="block font-mono text-muted-foreground">{selectedOrganization.id}</span>
          </TooltipContent>
        </Tooltip>
      ) : (
        <Popover
          modal
          open={open}
          onOpenChange={(next) => {
            if (!busy) setOpen(next)
          }}
        >
          <PopoverTrigger asChild>
            <Button
              variant="ghost"
              className="group -ml-1 h-6 max-w-full gap-1 border-0 px-1 text-muted-foreground focus-visible:-outline-offset-2"
              aria-label={`Switch organization: ${selectedOrganization.name}`}
            >
              <span className="truncate text-meta font-medium">{selectedOrganization.name}</span>
              <ChevronDown className="size-3.5 group-aria-expanded:rotate-180" />
            </Button>
          </PopoverTrigger>
          <PopoverContent
            aria-labelledby={titleId}
            align="start"
            collisionPadding={8}
            sideOffset={6}
            className="max-h-[var(--radix-popover-content-available-height)] w-80 max-w-[calc(100vw-1rem)] overflow-y-auto p-1"
          >
            <h2 id={titleId} className="px-2 py-1.5 text-meta font-medium text-muted-foreground">
              Organizations
            </h2>
            <OrganizationChoices
              onBusyChange={setBusy}
              currentId={selectedOrganization.id}
              leavesPage={destination.split('?')[0] !== pathname}
              onComplete={() => window.location.assign(destination)}
            />
          </PopoverContent>
        </Popover>
      )}
    </div>
  )
}
