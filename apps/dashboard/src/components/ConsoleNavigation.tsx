/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NavigationIcon, type NavigationIconName } from '@/components/NavigationIcon'
import { SidebarBalance } from '@/components/billing/SidebarBalance'
import { AccountAvatar, accountInitials } from '@/components/AccountAvatar'
import { Logo, LogoText } from '@/assets/Logo'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'

import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import { BOXLITE_DOCS_URL, BOXLITE_SLACK_URL } from '@/constants/ExternalLinks'
import { Theme, useTheme } from '@/contexts/ThemeContext'
import { RoutePath } from '@/enums/RoutePath'
import { OrganizationRolePermissionsEnum } from '@boxlite-ai/api-client'
import { OrganizationSwitcher } from './OrganizationExperience'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { accountSwitchPath } from '@/lib/auth-session'
import { cn } from '@/lib/utils'
import {
  BookOpen,
  ChevronDown,
  KeyRound,
  LogOut,
  UserRound,
  MessageCircle,
  Monitor,
  MoonIcon,
  MoreHorizontal,
  PanelLeft,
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
import { Fragment, useState, type ReactNode } from 'react'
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
    <div className="px-2 py-2">
      <div className="px-1 pb-2 font-sans text-meta uppercase tracking-[0.18em] text-muted-foreground">Theme</div>
      <ToggleGroup
        type="single"
        value={theme}
        onValueChange={(value) => {
          if (value) setTheme(value as Theme)
        }}
        size="sm"
        className="grid w-full grid-cols-3 gap-0"
      >
        {themeOptions.map((option) => (
          <ToggleGroupItem
            key={option.value}
            value={option.value}
            aria-label={`Use ${option.label.toLowerCase()} theme`}
            // Collapse shared borders; focus must paint above a selected neighbor.
            className={cn(
              'relative -ml-px h-9 justify-center gap-1.5 rounded-none border border-border text-meta text-muted-foreground transition-colors first:ml-0',
              'hover:bg-control-hover hover:text-foreground',
              'data-[state=on]:z-10 data-[state=on]:bg-selection data-[state=on]:text-selection-foreground data-[state=on]:font-semibold data-[state=on]:hover:bg-selection data-[state=on]:hover:text-selection-foreground',
              'focus-visible:z-20 focus-visible:border-border focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 ring-offset-background data-[state=on]:focus-visible:z-20',
            )}
          >
            {option.icon}
            <span>{option.label}</span>
          </ToggleGroupItem>
        ))}
      </ToggleGroup>
    </div>
  )
}

/** The same destinations power the desktop sidebar and compact menu. */
export function ConsoleNavigation({ isBannerVisible, children }: { isBannerVisible: boolean; children?: ReactNode }) {
  const { theme, setTheme } = useTheme()
  const { user } = useAuth()
  const { pathname: locationPathname, search, hash } = useLocation()
  // Quickstart is where Boxes sends an organization with no Boxes, so Boxes stays current there.
  const pathname = matchPath(RoutePath.QUICKSTART, locationPathname) ? RoutePath.BOXES : locationPathname
  const [sidebarOpen, setSidebarOpen] = useState(true)
  const [switchAccountOpen, setSwitchAccountOpen] = useState(false)

  const { selectedOrganization, authenticatedUserHasPermission } = useSelectedOrganization()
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
  const management: Destination[] = [{ label: 'Billing', path: RoutePath.BILLING, icon: 'billing' }]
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
    return (
      <Link
        key={item.path}
        to={item.path}
        aria-current={active ? 'page' : undefined}
        data-replay-label={item.label}
        className="console-nav w-full gap-3 aria-[current=page]:bg-muted aria-[current=page]:font-bold aria-[current=page]:text-primary"
      >
        <NavigationIcon name={item.icon} selected={active} />
        {item.label}
      </Link>
    )
  }

  function entry(item: Destination) {
    return (
      <DropdownMenuItem key={item.path} asChild>
        {link(item)}
      </DropdownMenuItem>
    )
  }
  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col">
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
        className={cn('sticky z-40 shrink-0 border-b bg-background', isBannerVisible ? 'top-16 md:top-12' : 'top-0')}
      >
        <div className="mx-auto flex h-[calc(var(--app-header-height,64px)-1px)] max-w-[1536px] items-center px-3 sm:px-6 lg:px-10">
          <button
            className="mr-3 hidden size-9 items-center justify-center rounded-lg text-muted-foreground hover:bg-muted focus-visible:ring-2 focus-visible:ring-ring min-[1160px]:inline-flex"
            aria-label={sidebarOpen ? 'Hide sidebar' : 'Show sidebar'}
            aria-expanded={sidebarOpen}
            aria-controls="console-destinations"
            onClick={() => setSidebarOpen(!sidebarOpen)}
          >
            <PanelLeft className="size-[18px]" />
          </button>
          <Link to={RoutePath.BOXES} aria-label="BoxLite home" className="flex shrink-0 items-center">
            <span className="hidden sm:inline-flex">
              <LogoText className="h-10 w-auto" />
            </span>
            <span className="inline-flex sm:hidden">
              <Logo decorative className="size-8" />
            </span>
          </Link>
          <div className="ml-3 flex min-w-0 flex-1 items-center border-l md:max-w-[230px] md:flex-initial [&>div]:m-0 [&>div]:max-w-full">
            <OrganizationSwitcher />
          </div>
          <div className="ml-auto hidden items-center gap-1 md:flex">
            <SidebarBalance />
            <Link
              className="console-nav"
              to={RoutePath.KEYS}
              aria-label="API Keys"
              aria-current={isActive(RoutePath.KEYS) ? 'page' : undefined}
              title="API Keys"
            >
              <KeyRound className="size-4" />
              <span className="hidden xl:inline">API Keys</span>
            </Link>
          </div>
          {/* Account actions and theme */}
          <DropdownMenu>
            <DropdownMenuTrigger
              aria-label={`Open profile menu for ${initials} ${userName}`}
              title="Profile"
              className="inline-flex h-11 max-w-[172px] rounded-[9px] shrink-0 items-center justify-center gap-2 px-2 text-body font-medium text-foreground transition-colors hover:bg-control-hover data-[state=open]:bg-selection data-[state=open]:hover:bg-selection focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
            >
              <AccountAvatar
                key={JSON.stringify([user?.profile.iss, user?.profile.sub, avatarUrl])}
                src={avatarUrl}
                initials={initials}
              />{' '}
              <span className="hidden min-w-0 truncate 2xl:inline">{userName}</span>
              <ChevronDown className="size-3.5 shrink-0 text-muted-foreground" />
            </DropdownMenuTrigger>
            <DropdownMenuContent
              side="bottom"
              align="end"
              sideOffset={8}
              collisionPadding={8}
              className="rounded-[12px] max-h-[var(--radix-dropdown-menu-content-available-height)] min-w-[min(18rem,calc(100vw_-_1rem))] max-w-[calc(100vw_-_1rem)] overflow-y-auto"
            >
              <DropdownMenuLabel className="flex flex-col gap-0.5">
                <span className="truncate text-body font-semibold text-foreground">{userName}</span>
                {user?.profile.email && user.profile.email !== userName && (
                  <span className="truncate font-mono text-meta font-normal text-muted-foreground">
                    {user.profile.email}
                  </span>
                )}
              </DropdownMenuLabel>
              <DropdownMenuSeparator />
              <ThemeMenuItems theme={theme} setTheme={setTheme} />
              <DropdownMenuSeparator />
              <DropdownMenuItem asChild className="cursor-pointer">
                <Link to={RoutePath.QUICKSTART}>
                  <BookOpen className="size-4" />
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

          <DropdownMenu>
            <DropdownMenuTrigger
              aria-label="Open navigation menu"
              className="console-nav size-11 justify-center min-[1160px]:hidden"
            >
              <MoreHorizontal className="size-5" />
            </DropdownMenuTrigger>
            <DropdownMenuContent
              align="end"
              collisionPadding={8}
              className="max-h-[var(--radix-dropdown-menu-content-available-height)] w-64 overflow-y-auto rounded-[12px] p-2"
            >
              {entry(boxes)}
              {groups.map((group) => (
                <Fragment key={group.label}>
                  <DropdownMenuLabel>{group.label}</DropdownMenuLabel>
                  {group.items.map(entry)}
                </Fragment>
              ))}
              <DropdownMenuSeparator className="md:hidden" />
              <DropdownMenuItem asChild className="md:hidden">
                <Link to={RoutePath.KEYS}>
                  <KeyRound className="size-4" />
                  API Keys
                </Link>
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </header>
      <div className="flex min-h-0 min-w-0 flex-1">
        <nav
          id="console-destinations"
          aria-label="Primary"
          className={cn(
            'sticky hidden h-[var(--app-content-height)] w-[196px] shrink-0 overflow-y-auto border-r bg-background px-3 py-5',
            'top-[calc(var(--app-header-height)_+_var(--app-banner-height))]',
            sidebarOpen && 'min-[1160px]:block',
          )}
        >
          {link(boxes)}
          {groups.map((group) => (
            <div key={group.label} role="group" aria-label={group.label} className="mt-5">
              <div className="mb-1 px-3 text-meta font-medium text-muted-foreground">{group.label}</div>
              {group.items.map(link)}
            </div>
          ))}
        </nav>
        <div className="flex min-h-0 min-w-0 flex-1 flex-col">{children}</div>
      </div>
    </div>
  )
}
