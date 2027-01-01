/* Copyright BoxLite AI, 2026 · SPDX-License-Identifier: AGPL-3.0 */
import type { ReactNode } from 'react'
import { Link } from 'react-router-dom'
import { Logo, LogoText } from '@/assets/Logo'
import { accountSwitchPath } from '@/lib/auth-session'

export function SetupHeader({ showCaption = true, identity }: { showCaption?: boolean; identity?: ReactNode }) {
  return (
    <header className="flex min-h-[60px] items-center justify-between gap-4 border-b border-border px-6 py-3 sm:px-10">
      <LogoText className="h-9 w-auto" />
      {identity ?? (showCaption && <span className="text-label text-muted-foreground">GET STARTED WITH BOXLITE</span>)}
    </header>
  )
}

export function AccountEntryLayout({
  label,
  identity,
  size = 'default',
  showSetupCaption = false,
  title,
  description,
  descriptionRole,
  children,
  footer,
  compactFooter = false,
}: {
  label?: string
  identity?: ReactNode
  size?: 'default' | 'compact' | 'recovery'
  showSetupCaption?: boolean
  title: string
  description?: string
  descriptionRole?: 'alert' | 'status'
  children?: ReactNode
  footer?: ReactNode
  compactFooter?: boolean
}) {
  const recovery = size === 'recovery'
  const width = size === 'compact' ? 'max-w-[408px]' : 'max-w-[560px]'
  return (
    <div
      className={`account-entry min-h-dvh bg-background font-sans text-foreground ${recovery ? 'grid place-items-center p-4' : ''}`}
    >
      {!recovery && <SetupHeader showCaption={showSetupCaption} identity={identity} />}
      <main
        className={
          recovery
            ? 'w-full max-w-[400px] rounded-surface border border-border bg-card p-6 text-center sm:p-8'
            : `mx-auto w-full px-6 py-12 sm:pt-20 ${width}`
        }
      >
        {recovery && <Logo decorative className="size-12" />}
        {label && <p className="mb-4 text-label text-muted-foreground">{label}</p>}
        <h1 className={recovery ? 'mt-4 text-section font-bold' : 'text-page font-semibold tracking-tight'}>{title}</h1>
        {description && (
          <p
            role={descriptionRole}
            className={`text-body text-muted-foreground ${recovery ? 'mt-2' : 'mt-3 leading-6'}`}
          >
            {description}
          </p>
        )}
        <div className={recovery ? undefined : size === 'compact' ? 'mt-6' : 'mt-8'}>{children}</div>
        {footer && <div className={`${compactFooter ? 'mt-6' : 'mt-10'} border-t border-border pt-5`}>{footer}</div>}
      </main>
    </div>
  )
}

export function SetupLayout(props: {
  title: string
  description: string
  children?: ReactNode
  compactFooter?: boolean
}) {
  return (
    <AccountEntryLayout
      {...props}
      label="Account setup"
      showSetupCaption
      footer={
        <Link
          to={accountSwitchPath(window.location.pathname + window.location.search)}
          className="text-body text-muted-foreground underline underline-offset-4 hover:text-foreground focus-visible:outline focus-visible:outline-2 focus-visible:outline-ring"
        >
          Use another account
        </Link>
      }
    />
  )
}
