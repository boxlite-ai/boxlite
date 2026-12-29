/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConfigContext } from '@/contexts/ConfigContext'
import { useContext } from 'react'
import { NavigationIcon, type NavigationIconName } from '@/components/NavigationIcon'
import { SidebarBalance } from '@/components/billing/SidebarBalance'
import { AccountAvatar, accountInitials } from '@/components/AccountAvatar'
import { ConsoleBrand } from '@/assets/Logo'
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'

import { Sheet, SheetContent, SheetTitle, SheetTrigger } from '@/components/ui/sheet'
import { BOXLITE_DOCS_URL, BOXLITE_SLACK_URL } from '@/constants/ExternalLinks'
import { Theme, useTheme } from '@/contexts/ThemeContext'
import { BOX_SEARCH_SHORTCUT_KEY, BoxSearchShortcut } from '@/contexts/BoxSearchShortcut'
import { getLocalStorageItem, setLocalStorageItem } from '@/lib/local-storage'
import { RoutePath } from '@/enums/RoutePath'
import { OrganizationRolePermissionsEnum } from '@boxlite-ai/api-client'
import { OrganizationSwitcher } from './OrganizationExperience'
import { useMatchMedia } from '@/hooks/useMatchMedia'
import { readSidebarExpanded, saveSidebarExpanded } from '@/lib/sidebar'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { useWebhookAccess } from '@/hooks/useWebhookAccess'
import { accountSwitchPath } from '@/lib/auth-session'
import { cn } from '@/lib/utils'
import {
  BookOpen,
  ChevronDown,
  Code2,
  KeyRound,
  LogOut,
  UserRound,
  MessageCircle,
  Monitor,
  MoonIcon,
  PanelLeft,
  ShieldCheck,
  SunIcon,
} from '@/components/ui/icon'
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogCancel,
  AlertDialogAction,
} from '@/components/ui/alert-dialog'
import { useRef, useState, type ReactNode } from 'react'
import { useAuth } from 'react-oidc-context'
import { Link, matchPath, useLocation } from 'react-router-dom'

interface Destination {
  label: string
  path: RoutePath
  icon: NavigationIconName
}

const themeOptions: { value: Theme; label: string; icon: React.ReactElement }[] = [
  { value: 'system', label: 'System', icon: <Monitor className="size-3.5" /> },
  { value: 'light', label: 'Light', icon: <SunIcon className="size-3.5" /> },
  { value: 'dark', label: 'Dark', icon: <MoonIcon className="size-3.5" /> },
]

/** Offers explicit light/dark choices while preserving the system-theme option in the account menu. */
function ThemeMenuItems({ theme, setTheme }: { theme: Theme; setTheme: (theme: Theme) => void }) {
  return (
    <DropdownMenuRadioGroup aria-label="Theme" value={theme} onValueChange={(value) => setTheme(value as Theme)}>
      <DropdownMenuLabel className="text-meta text-muted-foreground">Theme</DropdownMenuLabel>
      {themeOptions.map((option) => (
        <DropdownMenuRadioItem
          key={option.value}
          value={option.value}
          aria-label={`Use ${option.label.toLowerCase()} theme`}
          className="min-h-9 cursor-pointer gap-2 rounded-control data-[state=checked]:bg-selection data-[state=checked]:text-selection-foreground"
          onSelect={(event) => event.preventDefault()}
        >
          {option.icon}
          {option.label}
        </DropdownMenuRadioItem>
      ))}
    </DropdownMenuRadioGroup>
  )
}

// Radix hides either the whole background or individual branches around live regions.
// Leave regions that were already inert (like a collapsed sidebar) alone.
function syncModalFocus(root: HTMLDivElement | null) {
  if (!root) return
  const locked = new Set<HTMLElement>()
  const observer = new MutationObserver((records) => {
    for (const { target } of records) {
      if (!(target instanceof HTMLElement)) continue
      if (target.hasAttribute('data-aria-hidden')) {
        if (target.inert) continue
        locked.add(target)
        target.inert = true
      } else if (locked.delete(target)) {
        target.inert = false
      }
    }
  })
  observer.observe(root, { attributeFilter: ['data-aria-hidden'], subtree: true })
  return () => {
    observer.disconnect()
    for (const element of locked) element.inert = false
  }
}

/** The same destinations power the desktop sidebar and the narrow-screen drawer. */
export function ConsoleNavigation({ isBannerVisible, children }: { isBannerVisible: boolean; children?: ReactNode }) {
  const { theme, setTheme } = useTheme()
  const { user } = useAuth()
  const agentsEnabled = useContext(ConfigContext)?.agentsConsoleEnabled === true
  const { pathname: locationPathname, search, hash, key: locationKey } = useLocation()
  // Quickstart is where Boxes sends an organization with no Boxes, so Boxes stays current there.
  const pathname = matchPath(RoutePath.QUICKSTART, locationPathname) ? RoutePath.BOXES : locationPathname
  const compact = !useMatchMedia('(min-width: 1024px)')
  const [sidebarOpen, setSidebarOpen] = useState(readSidebarExpanded)
  const [searchShortcut, setSearchShortcut] = useState(() => getLocalStorageItem(BOX_SEARCH_SHORTCUT_KEY) !== 'false')
  const desktopToggle = useRef<HTMLButtonElement>(null)
  const [switchAccountOpen, setSwitchAccountOpen] = useState(false)

  const { selectedOrganization, authenticatedUserHasPermission } = useSelectedOrganization()
  const { organizationId: webhookOrganization } = useWebhookAccess()
  const canReadAuditLogs = authenticatedUserHasPermission(OrganizationRolePermissionsEnum.READ_AUDIT_LOGS)

  const accountName = user?.profile.name?.trim() || user?.profile.email?.trim() || ''
  const userName = accountName || 'Profile'
  const initials = accountInitials(accountName)
  const avatarUrl = user?.profile.picture?.trim() || undefined

  const isActive = (path: string) => pathname === path || pathname.startsWith(`${path}/`)

  const resources: Destination[] = [
    { label: 'Checkpoints', path: RoutePath.CHECKPOINTS, icon: 'checkpoint' },
    { label: 'Images', path: RoutePath.IMAGES, icon: 'images' },
    { label: 'Private registries', path: RoutePath.IMAGE_REGISTRIES, icon: 'registry' },
    { label: 'Volumes', path: RoutePath.VOLUMES, icon: 'volume' },
    { label: 'Domains', path: RoutePath.DOMAINS, icon: 'domain' },
    { label: 'Secrets', path: RoutePath.SECRETS, icon: 'secret' },
  ]
  const management: Destination[] = [{ label: 'API Keys', path: RoutePath.KEYS, icon: 'key' }]
  if (webhookOrganization) management.push({ label: 'Webhooks', path: RoutePath.WEBHOOKS, icon: 'webhook' })
  management.push({ label: 'Billing', path: RoutePath.BILLING, icon: 'billing' })
  if (selectedOrganization) management.push({ label: 'Organization', path: RoutePath.SETTINGS, icon: 'organization' })
  if (canReadAuditLogs) management.push({ label: 'Audit', path: RoutePath.AUDIT, icon: 'audit' })
  const groups: { label: string; items: Destination[] }[] = [
    { label: 'Resources', items: resources },
    {
      label: 'Applications',
      items: [
        { label: 'CI', path: RoutePath.CI, icon: 'ci' },
        { label: 'Applet', path: RoutePath.APPS, icon: 'app' },
      ],
    },
    { label: 'Management', items: management },
  ]
  const matches = (item: Destination) =>
    isActive(item.path) && !(item.path === RoutePath.IMAGES && isActive(RoutePath.IMAGE_REGISTRIES))
  const boxes: Destination = { label: 'Boxes', path: RoutePath.BOXES, icon: 'box' }

  function link(item: Destination) {
    const active = matches(item)
    if (item.path === RoutePath.BILLING) return <SidebarBalance key={item.path} active={active} />
    return (
      <Link
        key={item.path}
        to={item.path}
        aria-current={active ? 'page' : undefined}
        data-replay-label={item.label}
        className="console-nav w-full"
      >
        <NavigationIcon name={item.icon} selected={active} />
        {item.label}
      </Link>
    )
  }

  const destinations = (
    <nav
      id="console-destinations"
      inert={!compact && !sidebarOpen}
      aria-label="Primary"
      className={compact ? 'workspace-drawer' : 'workspace-links'}
    >
      {agentsEnabled && link({ label: 'Agents', path: RoutePath.AGENTS, icon: 'agent' })}
      {link(boxes)}
      {groups.map((group) => (
        <div key={group.label} role="group" aria-label={group.label} className="mt-4">
          <div className="mb-1 px-3 text-meta font-semibold text-muted-foreground">{group.label}</div>
          {group.items.map(link)}
        </div>
      ))}
    </nav>
  )

  return (
    <div ref={syncModalFocus} className="workspace" data-sidebar={!compact && sidebarOpen ? 'open' : 'closed'}>
      <a
        href="#workspace-content"
        className="sr-only focus:not-sr-only focus:fixed focus:left-3 focus:top-3 focus:z-50 focus:rounded-control focus:bg-card focus:px-4 focus:py-2 focus:ring-2 focus:ring-ring"
        onClick={(event) => {
          event.preventDefault()
          document.getElementById('workspace-content')?.focus()
        }}
      >
        Skip to content
      </a>
      <AlertDialog open={switchAccountOpen} onOpenChange={setSwitchAccountOpen}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Switch account?</AlertDialogTitle>
            <AlertDialogDescription>
              Any unsaved changes on this page will be discarded. Console terminal connections will close; running Boxes
              will keep running.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Stay here</AlertDialogCancel>
            <AlertDialogAction
              onClick={() => window.location.assign(accountSwitchPath(locationPathname + search + hash))}
            >
              Switch account
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <header
        aria-label="Application navigation"
        className={cn('workspace-navigation', isBannerVisible ? 'top-16 md:top-12' : 'top-0')}
      >
        {compact && (
          <Sheet key={locationKey}>
            <SheetTrigger aria-label="Show sidebar" title="Show sidebar" className="workspace-menu">
              <PanelLeft className="size-5" />
            </SheetTrigger>
            <SheetContent
              side="left"
              aria-describedby={undefined}
              className="workspace-sheet flex w-[min(18rem,calc(100vw_-_2rem))] flex-col gap-0 p-0 [&>button]:right-2.5 [&>button]:top-2.5 [&>button]:size-11"
              onCloseAutoFocus={(event) => {
                if (desktopToggle.current) {
                  event.preventDefault()
                  desktopToggle.current.focus({ preventScroll: true })
                }
              }}
            >
              <SheetTitle className="flex h-16 shrink-0 items-center gap-2.5 border-b px-6 font-sans text-em">
                <PanelLeft aria-hidden className="size-[18px] text-muted-foreground" />
                Navigation
              </SheetTitle>
              {destinations}
            </SheetContent>
          </Sheet>
        )}
        <div className="workspace-identity">
          <div className="console-identity">
            {!compact && sidebarOpen ? (
              <ConsoleBrand />
            ) : (
              <Link to={RoutePath.BOXES} aria-label="BoxLite home" className="w-fit focus-visible:outline-none">
                <ConsoleBrand />
              </Link>
            )}
            <OrganizationSwitcher />
          </div>
          {!compact && (
            <button
              ref={desktopToggle}
              type="button"
              className="workspace-collapse"
              title={sidebarOpen ? 'Hide sidebar' : 'Show sidebar'}
              aria-label={sidebarOpen ? 'Hide sidebar' : 'Show sidebar'}
              aria-expanded={sidebarOpen}
              aria-controls="console-destinations"
              onClick={() => {
                setSidebarOpen(!sidebarOpen)
                saveSidebarExpanded(!sidebarOpen)
              }}
            >
              <PanelLeft className="size-[18px]" />
            </button>
          )}
        </div>
        {!compact && destinations}
        {/* Account actions and theme */}
        <DropdownMenu modal={false}>
          <DropdownMenuTrigger
            aria-label={`Open profile menu for ${initials} ${userName}`}
            title="Profile"
            className="workspace-profile"
          >
            <AccountAvatar
              key={JSON.stringify([user?.profile.iss, user?.profile.sub, avatarUrl])}
              src={avatarUrl}
              initials={initials}
            />{' '}
            <span className="min-w-0 truncate">{userName}</span>
            <ChevronDown className="size-3.5 shrink-0 text-muted-foreground" />
          </DropdownMenuTrigger>
          <DropdownMenuContent
            side="bottom"
            align="end"
            sideOffset={8}
            collisionPadding={8}
            className="rounded-[12px] max-h-[var(--radix-dropdown-menu-content-available-height)] min-w-[min(18rem,calc(100vw_-_1rem))] max-w-[calc(100vw_-_1rem)] overflow-y-auto"
          >
            <DropdownMenuLabel className="flex min-w-0 flex-col gap-0.5">
              <span className="truncate text-body font-semibold text-foreground">{userName}</span>
              {user?.profile.email && user.profile.email !== userName && (
                <span className="truncate font-mono text-meta font-normal text-muted-foreground">
                  {user.profile.email}
                </span>
              )}
            </DropdownMenuLabel>
            <DropdownMenuSeparator />
            <DropdownMenuItem asChild className="cursor-pointer">
              <Link to={RoutePath.PRIVACY}>
                <ShieldCheck className="size-4" />
                Privacy
              </Link>
            </DropdownMenuItem>
            <DropdownMenuSeparator />
            <ThemeMenuItems theme={theme} setTheme={setTheme} />
            <DropdownMenuSeparator />
            <DropdownMenuCheckboxItem
              checked={searchShortcut}
              onCheckedChange={(enabled) => {
                setSearchShortcut(enabled)
                setLocalStorageItem(BOX_SEARCH_SHORTCUT_KEY, String(enabled))
              }}
            >
              Use / to search Boxes and Secrets
            </DropdownMenuCheckboxItem>
            <DropdownMenuSeparator />
            {agentsEnabled && (
              <DropdownMenuItem asChild className="cursor-pointer">
                <Link to={RoutePath.AGENT_ACCOUNTS}>
                  <KeyRound className="size-4" />
                  Agent accounts
                </Link>
              </DropdownMenuItem>
            )}
            <DropdownMenuItem asChild className="cursor-pointer">
              <Link to={RoutePath.QUICKSTART}>
                <Code2 className="size-4" />
                Quickstart
              </Link>
            </DropdownMenuItem>
            <DropdownMenuItem asChild className="cursor-pointer">
              <a href={BOXLITE_DOCS_URL} target="_blank" rel="noopener noreferrer">
                <BookOpen className="size-4" />
                Docs
              </a>
            </DropdownMenuItem>
            <DropdownMenuItem asChild className="cursor-pointer">
              <a href={BOXLITE_SLACK_URL} target="_blank" rel="noopener noreferrer">
                <MessageCircle className="size-4" />
                Discord
              </a>
            </DropdownMenuItem>
            <DropdownMenuSeparator />
            <DropdownMenuItem className="cursor-pointer" onSelect={() => setSwitchAccountOpen(true)}>
              <UserRound className="size-4" />
              Switch account
            </DropdownMenuItem>
            <DropdownMenuItem className="cursor-pointer" onClick={() => window.location.assign(RoutePath.LOGOUT)}>
              <LogOut className="size-4" />
              Sign out
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </header>
      <div
        id="workspace-content"
        tabIndex={-1}
        className="workspace-content flex min-h-0 min-w-0 flex-1 flex-col focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
      >
        <BoxSearchShortcut.Provider value={searchShortcut}>{children}</BoxSearchShortcut.Provider>
      </div>
    </div>
  )
}
