/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NavigationIcon, type NavigationIconName } from '@/components/NavigationIcon'
import { SidebarBalance } from '@/components/billing/SidebarBalance'
import { AccountAvatar } from '@/components/AccountAvatar'
import { LogoText } from '@/assets/Logo'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip'
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover'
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
  Building2,
  CreditCardIcon,
  ChevronDown,
  FileText,
  KeyRound,
  LogOut,
  UserRound,
  MessageCircle,
  Monitor,
  MoonIcon,
  MoreHorizontal,
  PanelLeft,
  Pin,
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
import { Fragment, useEffect, useRef, useState, type ReactNode } from 'react'
import { useAuth } from 'react-oidc-context'
import { Link, matchPath, useLocation } from 'react-router-dom'

interface SidebarProps {
  isBannerVisible: boolean
  version: string
  children?: ReactNode
}

interface NavItem {
  icon: NavigationIconName
  label: string
  path: RoutePath | string
  children?: { label: string; path: RoutePath; icon: NavigationIconName }[]
}

/** Navigation ownership follows declared children, even when their URLs are siblings. */
function matchesNavItem(pathname: string, item: NavItem): boolean {
  return [item.path, ...(item.children?.map((child) => child.path) ?? [])].some(
    (path) => pathname === path || pathname.startsWith(`${path}/`),
  )
}

const PRIMARY_NAV_ITEMS: NavItem[] = [
  {
    label: 'Boxes',
    icon: 'box',
    path: RoutePath.BOXES,
    children: [
      {
        label: 'All Boxes',
        path: RoutePath.BOXES,
        icon: 'box',
      },
      {
        label: 'Checkpoints',
        path: RoutePath.CHECKPOINTS,
        icon: 'checkpoint',
      },
    ],
  },
  {
    label: 'Images',
    icon: 'images',
    path: RoutePath.IMAGES,
    children: [
      {
        label: 'Image library',
        path: RoutePath.IMAGES,
        icon: 'images',
      },
      {
        label: 'Private registries',
        path: RoutePath.IMAGE_REGISTRIES,
        icon: 'registry',
      },
    ],
  },
  {
    label: 'Volumes',
    icon: 'volume',
    path: RoutePath.VOLUMES,
  },
  { label: 'Domains', icon: 'domain', path: RoutePath.DOMAINS },
  { label: 'Secrets', icon: 'secret', path: RoutePath.SECRETS },
]

const APPLICATION_NAV_ITEMS: NavItem[] = [
  {
    label: 'CI',
    icon: 'ci',
    path: RoutePath.CI,
  },
  { label: 'Applet', icon: 'app', path: RoutePath.APPS },
]
const NAV_SECTIONS = [
  { label: 'Infrastructure', items: PRIMARY_NAV_ITEMS },
  { label: 'Applications', items: APPLICATION_NAV_ITEMS },
]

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

const NAVIGATION_EXPANDED_KEY = 'boxlite-navigation-expanded'
const NAVIGATION_WIDTH = { compact: 'w-[64px]', expanded: 'w-[224px]' }
const CURRENT_NAV_ITEM_CLASS = 'bg-sidebar-accent font-medium text-sidebar-accent-foreground hover:bg-sidebar-accent'

/** Storage may be unavailable; the navigation still defaults to a usable compact rail. */
function readExpandedPreference(): boolean {
  try {
    return localStorage.getItem(NAVIGATION_EXPANDED_KEY) === 'true'
  } catch {
    return false
  }
}

/** Full-height desktop navigation beside the application header and route content. */
export function Sidebar({ isBannerVisible, children }: SidebarProps) {
  const { theme, setTheme } = useTheme()
  const { user } = useAuth()
  const { pathname: locationPathname, search, hash } = useLocation()
  // Quickstart is where Boxes sends an organization with no Boxes, so Boxes stays current there.
  const pathname = matchPath(RoutePath.QUICKSTART, locationPathname) ? RoutePath.BOXES : locationPathname
  const [switchAccountOpen, setSwitchAccountOpen] = useState(false)
  const [expanded, setExpanded] = useState(readExpandedPreference)
  const [peeking, setPeeking] = useState(false)
  const [activeNavigationPopover, setActiveNavigationPopover] = useState<string | null>(null)
  const managementPopoverOpen = activeNavigationPopover === 'Management'
  const changeNavigationPopover = (label: string, open: boolean) => {
    setActiveTooltip(null)
    setActiveNavigationPopover((current) => (open ? label : current === label ? null : current))
  }
  const showLabels = expanded || peeking
  const [activeTooltip, setActiveTooltip] = useState<string | null>(null)
  useEffect(() => {
    setActiveTooltip(null)
    setActiveNavigationPopover(null)
  }, [showLabels, pathname])
  /** Only compact navigation needs labels; stale close events cannot dismiss another item. */
  const navigationTooltipProps = (label: string) => ({
    open: !showLabels && !activeNavigationPopover && activeTooltip === label,
    delayDuration: 300,
    disableHoverableContent: true,
    onOpenChange: (open: boolean) => {
      setActiveTooltip((current) => (open && !showLabels ? label : current === label ? null : current))
    },
  })
  const panelRef = useRef<HTMLDivElement>(null)
  /** Radix loops Tab even in nonmodal popovers; continue the compact rail's tab order at either edge. */
  const handleNavigationTab = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== 'Tab' || event.altKey || event.ctrlKey || event.metaKey) return
    const links = event.currentTarget.querySelectorAll<HTMLAnchorElement>('a[href]')
    const edge = links[event.shiftKey ? 0 : links.length - 1]
    if (document.activeElement !== edge && !(event.shiftKey && document.activeElement === event.currentTarget)) return
    const controls = Array.from(
      panelRef.current?.querySelectorAll<HTMLElement>('a[href], button:not([disabled])') ?? [],
    ).filter((element) => element.tabIndex >= 0 && !element.closest('[hidden]'))
    const triggerIndex = controls.findIndex(
      (element) => element.getAttribute('aria-controls') === event.currentTarget.id,
    )
    if (triggerIndex < 0) return
    const popup = event.currentTarget
    const trigger = controls[triggerIndex]
    // When the trigger is the rail's last control, Tab continues with the page after the rail.
    const target =
      controls[triggerIndex + (event.shiftKey ? -1 : 1)] ??
      (event.shiftKey
        ? undefined
        : Array.from(document.querySelectorAll<HTMLElement>('a[href], button:not([disabled])')).find(
            (element) =>
              element.tabIndex >= 0 &&
              !element.closest('[hidden]') &&
              !popup.contains(element) &&
              !panelRef.current?.contains(element) &&
              Boolean(trigger.compareDocumentPosition(element) & Node.DOCUMENT_POSITION_FOLLOWING),
          ))
    if (!target) return
    event.preventDefault()
    event.stopPropagation()
    target.focus()
    setActiveNavigationPopover(null)
  }
  const pointerInside = useRef(false)
  const openTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const closeTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const navigationToggleRef = useRef<HTMLButtonElement>(null)
  const previewTriggerRef = useRef<HTMLElement | null>(null)
  const restoreToggleFocus = useRef(false)
  /** Navigation previews share timer ownership and never change the saved layout. */
  const openPreview = (trigger: HTMLElement) => {
    clearTimeout(openTimer.current)
    clearTimeout(closeTimer.current)
    previewTriggerRef.current = trigger
    setPeeking(true)
  }
  /** Only explicit layout controls persist expansion. */
  const toggleNavigation = () => {
    clearTimeout(openTimer.current)
    clearTimeout(closeTimer.current)
    setPeeking(false)
    restoreToggleFocus.current = true
    setExpanded((value) => !value)
  }
  /** Dismiss temporary navigation without changing the persistent layout choice. */
  const dismissPreview = () => {
    clearTimeout(openTimer.current)
    clearTimeout(closeTimer.current)
    setPeeking(false)
    const trigger = previewTriggerRef.current
    const focusTarget = trigger?.isConnected ? trigger : navigationToggleRef.current
    focusTarget?.focus()
  }
  /** Keep keyboard-operated children mounted until focus leaves the preview. */
  const schedulePreviewClose = () => {
    clearTimeout(openTimer.current)
    clearTimeout(closeTimer.current)
    closeTimer.current = setTimeout(() => {
      const focusedChild =
        panelRef.current?.contains(document.activeElement) &&
        document.activeElement !== navigationToggleRef.current &&
        document.activeElement?.matches(':focus-visible')
      if (!focusedChild) setPeeking(false)
    }, 150)
  }
  useEffect(
    () => () => {
      clearTimeout(openTimer.current)
      clearTimeout(closeTimer.current)
    },
    [],
  )
  const [managementOpen, setManagementOpen] = useState(false)
  const [openGroups, setOpenGroups] = useState<string[]>([])
  useEffect(() => {
    try {
      localStorage.setItem(NAVIGATION_EXPANDED_KEY, String(expanded))
    } catch {
      /* Optional preference. */
    }
    if (restoreToggleFocus.current) {
      navigationToggleRef.current?.focus()
      restoreToggleFocus.current = false
    }
  }, [expanded])
  useEffect(() => {
    const activeGroup = [...PRIMARY_NAV_ITEMS, ...APPLICATION_NAV_ITEMS].find(
      (item) => item.children && matchesNavItem(pathname, item),
    )
    if (activeGroup)
      setOpenGroups((groups) => (groups.includes(activeGroup.path) ? groups : [...groups, activeGroup.path]))
    if (
      [RoutePath.BILLING, RoutePath.SETTINGS, RoutePath.AUDIT].some(
        (path) => pathname === path || pathname.startsWith(`${path}/`),
      )
    )
      setManagementOpen(true)
  }, [pathname])
  const { selectedOrganization, authenticatedUserHasPermission } = useSelectedOrganization()
  const canReadAuditLogs = authenticatedUserHasPermission(OrganizationRolePermissionsEnum.READ_AUDIT_LOGS)

  const accountName = user?.profile.name?.trim() || user?.profile.email?.trim() || ''
  const userName = accountName || 'Profile'
  const avatarUrl = user?.profile.picture?.trim() || undefined

  const isActive = (path: string) => pathname === path || pathname.startsWith(`${path}/`)
  const railItemClass = (active: boolean) =>
    cn(
      'flex h-[38px] min-w-0 shrink items-center gap-3 rounded-none text-em leading-5 font-normal text-foreground transition-colors hover:bg-[hsl(var(--sidebar-hover))] hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring',
      showLabels ? 'w-full justify-start px-3' : 'w-10 justify-center',
      active && CURRENT_NAV_ITEM_CLASS,
    )
  const childItemClass = (active: boolean) =>
    cn(
      'flex min-h-8 items-center gap-3 rounded-none px-3 text-body font-normal text-muted-foreground transition-colors hover:bg-[hsl(var(--sidebar-hover))] hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring',
      active && CURRENT_NAV_ITEM_CLASS,
    )

  const managementActive = isActive(RoutePath.BILLING) || isActive(RoutePath.SETTINGS) || isActive(RoutePath.AUDIT)
  const managementLinks = [
    {
      label: 'Billing',
      path: RoutePath.BILLING,
      icon: 'billing' as const,
    },
    ...(selectedOrganization
      ? [
          {
            label: 'Organization',
            path: RoutePath.SETTINGS,
            icon: 'organization' as const,
          },
        ]
      : []),
    ...(canReadAuditLogs
      ? [
          {
            label: 'Audit',
            path: RoutePath.AUDIT,
            icon: 'audit' as const,
          },
        ]
      : []),
  ].map((item) => (
    <Link
      key={item.path}
      to={item.path}
      aria-current={isActive(item.path) ? 'page' : undefined}
      className={childItemClass(isActive(item.path))}
      onClick={(event) => {
        if (event.button === 0 && !event.metaKey && !event.ctrlKey && !event.shiftKey && !event.altKey)
          setActiveNavigationPopover(null)
      }}
    >
      <span className="inline-flex size-[18px] shrink-0 items-center justify-center">
        <NavigationIcon name={item.icon} selected={isActive(item.path)} className="size-4" />
      </span>
      <span className="truncate" data-replay-label={item.label}>
        {item.label}
      </span>
    </Link>
  ))
  const managementButton = (
    <button
      type="button"
      aria-label="Toggle Management navigation"
      aria-haspopup={showLabels ? undefined : 'dialog'}
      aria-expanded={showLabels ? managementOpen : managementPopoverOpen}
      aria-controls={showLabels ? 'management-navigation' : 'management-popover'}
      onClick={(event) => {
        if (showLabels) {
          if (!expanded) openPreview(event.currentTarget)
          setManagementOpen(!managementOpen)
        }
      }}
      className={cn(
        railItemClass(managementActive && !(showLabels && managementOpen)),
        managementActive && 'text-foreground',
        managementPopoverOpen && 'bg-control-hover text-foreground',
      )}
    >
      <NavigationIcon name="management" selected={managementActive && !(showLabels && managementOpen)} />
      {showLabels && (
        <>
          <span data-replay-label="Management">Management</span>
          <ChevronDown
            className={cn('ml-auto size-3.5 shrink-0', !managementOpen && '-rotate-90')}
            aria-hidden="true"
          />
        </>
      )}
    </button>
  )

  const managementEntries = (
    <>
      <DropdownMenuItem asChild>
        <Link to={RoutePath.BILLING} aria-current={isActive(RoutePath.BILLING) ? 'page' : undefined}>
          <CreditCardIcon className="size-4" />
          Billing
        </Link>
      </DropdownMenuItem>
      {selectedOrganization && (
        <DropdownMenuItem asChild>
          <Link to={RoutePath.SETTINGS} aria-current={isActive(RoutePath.SETTINGS) ? 'page' : undefined}>
            <Building2 className="size-4" />
            Organization
          </Link>
        </DropdownMenuItem>
      )}
      {canReadAuditLogs && (
        <DropdownMenuItem asChild>
          <Link to={RoutePath.AUDIT} aria-current={isActive(RoutePath.AUDIT) ? 'page' : undefined}>
            <FileText className="size-4" />
            Audit
          </Link>
        </DropdownMenuItem>
      )}
    </>
  )

  const navigationControl = (
    <button
      ref={expanded ? navigationToggleRef : undefined}
      type="button"
      aria-label={expanded ? 'Collapse navigation' : 'Pin navigation'}
      aria-expanded={expanded ? true : undefined}
      aria-controls="primary-navigation"
      title={expanded ? 'Collapse navigation' : 'Pin navigation'}
      onClick={toggleNavigation}
      className="mr-2 flex size-9 shrink-0 items-center justify-center rounded-none text-muted-foreground hover:bg-control-hover hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
    >
      {expanded ? (
        <PanelLeft className="size-[18px]" aria-hidden="true" />
      ) : (
        <Pin className="size-[18px]" aria-hidden="true" />
      )}
    </button>
  )

  return (
    <div className="flex min-h-0 min-w-0 flex-1">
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
      <aside
        aria-label="Feature navigation"
        className={cn(
          'sticky top-[var(--app-banner-height,0px)] z-[45] hidden h-[calc(100svh_-_var(--app-banner-height,0px))] shrink-0 font-sans text-body md:block',
          expanded ? NAVIGATION_WIDTH.expanded : NAVIGATION_WIDTH.compact,
        )}
      >
        <div
          ref={panelRef}
          data-state={expanded ? 'expanded' : peeking ? 'preview' : 'compact'}
          className={cn(
            'absolute inset-y-0 left-0 flex flex-col items-center border-r border-sidebar-border bg-sidebar pb-3',
            showLabels ? NAVIGATION_WIDTH.expanded : NAVIGATION_WIDTH.compact,
            peeking && !expanded && 'shadow-[8px_0_24px_-12px_rgba(0,0,0,0.3)] bg-popover',
          )}
          onPointerEnter={() => {
            pointerInside.current = true
            clearTimeout(closeTimer.current)
          }}
          onPointerLeave={() => {
            pointerInside.current = false
            schedulePreviewClose()
          }}
          onBlur={(event) => {
            if (!pointerInside.current && !event.currentTarget.contains(event.relatedTarget)) schedulePreviewClose()
          }}
          onKeyDown={(event) => {
            if (event.key === 'Escape' && peeking) {
              event.preventDefault()
              dismissPreview()
            }
          }}
        >
          <div className="flex h-[var(--app-header-height,48px)] w-full shrink-0 items-center justify-between border-b border-border">
            {expanded ? (
              <>
                <Link
                  to={RoutePath.BOXES}
                  aria-label="BoxLite home"
                  className="flex h-full items-center px-3 text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
                >
                  <span className="flex w-[115px] shrink-0 overflow-hidden">
                    <LogoText className="h-[43.2px] w-auto max-w-none shrink-0" />
                  </span>
                </Link>
                {navigationControl}
              </>
            ) : (
              <>
                <button
                  ref={navigationToggleRef}
                  type="button"
                  aria-label={peeking ? 'Keep navigation expanded' : 'Expand navigation'}
                  aria-expanded={peeking}
                  aria-controls="primary-navigation"
                  title={peeking ? 'Keep navigation expanded' : 'Expand navigation'}
                  onPointerEnter={(event) => {
                    if (event.pointerType !== 'mouse') return
                    clearTimeout(openTimer.current)
                    const trigger = event.currentTarget
                    openTimer.current = setTimeout(() => openPreview(trigger), 350)
                  }}
                  onPointerLeave={() => clearTimeout(openTimer.current)}
                  onClick={toggleNavigation}
                  className="flex h-full min-w-0 flex-1 items-center px-3 text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
                >
                  <span className={cn('flex shrink-0 overflow-hidden', peeking ? 'w-[115px]' : 'w-[38px]')}>
                    <LogoText className="h-[43.2px] w-auto max-w-none shrink-0" />
                  </span>
                </button>
                {peeking && navigationControl}
              </>
            )}
          </div>
          <nav
            id="primary-navigation"
            aria-label="Primary"
            className="hidden min-h-0 w-full flex-1 flex-col items-center gap-3 overflow-y-auto overflow-x-hidden px-2 py-4 md:flex"
          >
            {NAV_SECTIONS.map((section, index) => (
              <div
                key={section.label}
                role="group"
                aria-label={section.label}
                className={cn(
                  'flex w-full shrink-0 flex-col items-center gap-0.5',
                  index > 0 && 'border-t border-border pt-3',
                )}
              >
                {showLabels && (
                  <div className="w-full px-3 pb-2 text-label leading-4 uppercase tracking-[0.1em] text-muted-foreground">
                    {section.label}
                  </div>
                )}
                {section.items.map((item) => {
                  const groupOpen = openGroups.includes(item.path)
                  const expandedGroup = showLabels && Boolean(item.children)
                  const groupActive = matchesNavItem(pathname, item)
                  const selected = groupActive && !(expandedGroup && groupOpen)
                  const currentChild = item.children?.filter((child) => isActive(child.path)).at(-1)
                  if (!showLabels && item.children) {
                    const popupOpen = activeNavigationPopover === item.label
                    return (
                      <Popover
                        key={item.path}
                        open={popupOpen}
                        onOpenChange={(open) => changeNavigationPopover(item.label, open)}
                      >
                        <Tooltip {...navigationTooltipProps(item.label)}>
                          <TooltipTrigger asChild>
                            <PopoverTrigger asChild>
                              <button
                                type="button"
                                aria-label={`Toggle ${item.label} navigation`}
                                aria-description={currentChild ? `Current section: ${currentChild.label}` : undefined}
                                className={cn(
                                  railItemClass(groupActive),
                                  popupOpen && 'bg-control-hover text-foreground',
                                )}
                              >
                                <NavigationIcon name={item.icon} selected={groupActive} />
                              </button>
                            </PopoverTrigger>
                          </TooltipTrigger>
                          <TooltipContent side="right" sideOffset={12}>
                            {item.label}
                          </TooltipContent>
                        </Tooltip>
                        <PopoverContent
                          aria-label={`${item.label} navigation`}
                          onKeyDownCapture={handleNavigationTab}
                          side="right"
                          align="start"
                          sideOffset={12}
                          collisionPadding={12}
                          className="w-52 p-2"
                        >
                          <div className="px-3 pb-2 pt-1 text-body font-medium">{item.label}</div>
                          <nav aria-label={item.label} className="space-y-0.5">
                            {item.children.map((child) => (
                              <Link
                                key={child.path}
                                to={child.path}
                                aria-current={currentChild === child ? 'page' : undefined}
                                className={childItemClass(currentChild === child)}
                                onClick={(event) => {
                                  if (
                                    event.button === 0 &&
                                    !event.metaKey &&
                                    !event.ctrlKey &&
                                    !event.shiftKey &&
                                    !event.altKey
                                  )
                                    setActiveNavigationPopover(null)
                                }}
                              >
                                <span className="inline-flex size-[18px] shrink-0 items-center justify-center">
                                  <NavigationIcon
                                    name={child.icon}
                                    selected={currentChild === child}
                                    className="size-4"
                                  />
                                </span>
                                <span className="truncate" data-replay-label={child.label}>
                                  {child.label}
                                </span>
                              </Link>
                            ))}
                          </nav>
                        </PopoverContent>
                      </Popover>
                    )
                  }
                  return (
                    <div key={item.path} className={cn('shrink-0', showLabels && 'w-full')}>
                      <div
                        className={cn(
                          'group/nav-row flex items-center rounded-none',
                          expandedGroup && 'hover:bg-[hsl(var(--sidebar-hover))]',
                          expandedGroup && selected && CURRENT_NAV_ITEM_CLASS,
                        )}
                      >
                        <Tooltip {...navigationTooltipProps(item.label)}>
                          <TooltipTrigger asChild>
                            <Link
                              to={item.path}
                              aria-label={
                                !showLabels && currentChild
                                  ? `${item.label}, current section: ${currentChild.label}`
                                  : undefined
                              }
                              aria-current={
                                isActive(item.path) && !(showLabels && item.children && groupOpen) ? 'page' : undefined
                              }
                              className={cn(
                                railItemClass(selected && !expandedGroup),
                                expandedGroup && 'hover:bg-transparent group-hover/nav-row:text-foreground',
                                groupActive && 'text-foreground',
                                selected && 'font-medium',
                              )}
                            >
                              <NavigationIcon name={item.icon} selected={selected} />
                              <span className={showLabels ? 'truncate' : 'sr-only'} data-replay-label={item.label}>
                                {item.label}
                              </span>
                            </Link>
                          </TooltipTrigger>
                          {!showLabels && (
                            <TooltipContent side="right" sideOffset={12}>
                              {item.label}
                            </TooltipContent>
                          )}
                        </Tooltip>
                        {showLabels && item.children && (
                          <button
                            type="button"
                            aria-label={`Toggle ${item.label} navigation`}
                            aria-expanded={groupOpen}
                            aria-controls={`${item.label.toLowerCase()}-navigation`}
                            onClick={() =>
                              setOpenGroups((groups) =>
                                groupOpen ? groups.filter((path) => path !== item.path) : [...groups, item.path],
                              )
                            }
                            className="mr-1 flex size-8 shrink-0 items-center justify-center rounded-none text-muted-foreground group-hover/nav-row:text-foreground hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
                          >
                            <ChevronDown
                              className={cn('size-3.5 transition-transform', !groupOpen && '-rotate-90')}
                              aria-hidden="true"
                            />
                          </button>
                        )}
                      </div>
                      {showLabels && item.children && (
                        <div
                          id={`${item.label.toLowerCase()}-navigation`}
                          hidden={!groupOpen}
                          className="mt-0.5 space-y-0.5 pb-2"
                        >
                          {item.children.map((child) => (
                            <Link
                              key={child.path}
                              to={child.path}
                              aria-current={currentChild === child ? 'page' : undefined}
                              className={childItemClass(currentChild === child)}
                            >
                              <span className="inline-flex size-[18px] shrink-0 items-center justify-center">
                                <NavigationIcon
                                  name={child.icon}
                                  selected={currentChild === child}
                                  className="size-4"
                                />
                              </span>
                              <span className="truncate" data-replay-label={child.label}>
                                {child.label}
                              </span>
                            </Link>
                          ))}
                        </div>
                      )}
                    </div>
                  )
                })}
              </div>
            ))}
            <div className="h-px w-full shrink-0 bg-border" />
            <div className={cn('shrink-0', showLabels && 'w-full')}>
              <Popover
                open={!showLabels && managementPopoverOpen}
                onOpenChange={(open) => {
                  if (!showLabels) changeNavigationPopover('Management', open)
                }}
              >
                <Tooltip {...navigationTooltipProps('Management')}>
                  <TooltipTrigger asChild>
                    <PopoverTrigger asChild>{managementButton}</PopoverTrigger>
                  </TooltipTrigger>
                  {!showLabels && <TooltipContent side="right">Management</TooltipContent>}
                </Tooltip>
                {showLabels ? (
                  <div id="management-navigation" hidden={!managementOpen} className="mt-0.5 space-y-0.5 pb-2">
                    {managementLinks}
                  </div>
                ) : (
                  <PopoverContent
                    id="management-popover"
                    aria-label="Management navigation"
                    onKeyDownCapture={handleNavigationTab}
                    side="right"
                    align="start"
                    sideOffset={12}
                    collisionPadding={12}
                    className="w-52 p-2"
                  >
                    <div className="px-3 pb-2 pt-1 text-body font-medium">Management</div>
                    <nav aria-label="Management" className="space-y-0.5">
                      {managementLinks}
                    </nav>
                  </PopoverContent>
                )}
              </Popover>
            </div>
          </nav>
          <div className="flex w-full shrink-0 flex-col items-center gap-2 px-2 pt-2">
            <SidebarBalance expanded={showLabels} />
          </div>
        </div>
      </aside>
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <header
          aria-label="Application navigation"
          className={cn(
            'sticky z-40 flex h-[var(--app-header-height,60px)] w-full shrink-0 items-center border-b border-border bg-background font-sans text-body',
            isBannerVisible ? 'top-16 md:top-12' : 'top-0',
          )}
        >
          <OrganizationSwitcher />
          <div className="hidden min-w-0 flex-1 md:block" />

          <Link
            to={RoutePath.KEYS}
            aria-label="API Keys"
            aria-current={isActive(RoutePath.KEYS) ? 'page' : undefined}
            title="API Keys"
            className={cn(
              'mr-2 md:mr-8 inline-flex h-9 shrink-0 items-center gap-2 px-3 text-muted-foreground hover:bg-control-hover hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring',
              'hidden md:inline-flex',
              isActive(RoutePath.KEYS) && 'bg-selection text-selection-foreground hover:bg-selection',
            )}
          >
            <KeyRound className="size-[18px]" aria-hidden="true" />
            <span className="hidden sm:inline" data-replay-label="API Keys">
              API Keys
            </span>
          </Link>

          {/* Account actions and theme */}
          <DropdownMenu>
            <DropdownMenuTrigger
              aria-label="Open profile menu"
              title="Profile"
              className="mr-0 xs:mr-3 inline-flex h-9 max-w-[240px] shrink-0 items-center justify-center gap-2 px-2 text-body font-medium text-foreground transition-colors hover:bg-control-hover data-[state=open]:bg-selection data-[state=open]:hover:bg-selection focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
            >
              <AccountAvatar
                key={JSON.stringify([user?.profile.iss, user?.profile.sub, avatarUrl])}
                src={avatarUrl}
                name={accountName}
              />
              <span className="hidden min-w-0 truncate md:inline">{userName}</span>
              <ChevronDown className="size-3.5 shrink-0 text-muted-foreground" />
            </DropdownMenuTrigger>
            <DropdownMenuContent
              side="bottom"
              align="end"
              sideOffset={8}
              collisionPadding={8}
              className="max-h-[var(--radix-dropdown-menu-content-available-height)] min-w-[min(18rem,calc(100vw_-_1rem))] max-w-[calc(100vw_-_1rem)] overflow-y-auto"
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

          {/* mobile: search + nav */}
          <DropdownMenu>
            <DropdownMenuTrigger
              aria-label="Open navigation menu"
              className="inline-flex h-full items-center border-l border-border px-5 text-muted-foreground outline-none transition-colors hover:text-foreground md:hidden"
            >
              <MoreHorizontal className="size-4" />
            </DropdownMenuTrigger>
            <DropdownMenuContent
              align="end"
              collisionPadding={8}
              className="max-h-[var(--radix-dropdown-menu-content-available-height)] min-w-[14rem] overflow-y-auto"
            >
              {NAV_SECTIONS.map((section) => (
                <div key={section.label}>
                  <DropdownMenuLabel>{section.label}</DropdownMenuLabel>
                  {section.items.map((item) => (
                    <Fragment key={item.path}>
                      {item.children && <DropdownMenuLabel>{item.label}</DropdownMenuLabel>}
                      {(item.children ?? [item]).map((child) => (
                        <DropdownMenuItem key={child.path} asChild className="cursor-pointer">
                          <Link to={child.path} data-replay-label={child.label}>
                            {child.label}
                          </Link>
                        </DropdownMenuItem>
                      ))}
                    </Fragment>
                  ))}
                </div>
              ))}
              <DropdownMenuSeparator />
              <DropdownMenuLabel>Management</DropdownMenuLabel>
              <DropdownMenuItem asChild className="cursor-pointer">
                <Link to={RoutePath.KEYS}>
                  <KeyRound className="size-4" />
                  API Keys
                </Link>
              </DropdownMenuItem>
              {managementEntries}
            </DropdownMenuContent>
          </DropdownMenu>
        </header>
        {children}
      </div>
    </div>
  )
}
