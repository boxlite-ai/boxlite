/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { usePageTitle } from '@/hooks/usePageTitle'
import { useCallback, useEffect, useState, type MouseEvent } from 'react'
import { Link, Navigate } from 'react-router-dom'
import { useApi } from '@/hooks/useApi'
import { clearCiConnectSession, getCiConnectSession, completeCiRedirect } from '@/lib/ci-connect'
import { useAuth } from 'react-oidc-context'
import { saveOrganizationSession } from '@/lib/organization-session'
import { LoadingStatus } from '@/components/LoadingStatus'
import { AsciiButton } from '@/components/ascii'
import { CiOrganizationRecovery } from '@/components/CiAccountPicker'
import { CiFirstJobGuide } from '@/components/ci/CiFirstJobGuide'
import { ArrowLeft } from '@/components/ui/icon'
import { RoutePath } from '@/enums/RoutePath'
import { toast } from 'sonner'

export default function CiConnectCallback() {
  usePageTitle('Connect GitHub')
  const api = useApi()
  const { user } = useAuth()
  const userId = user?.profile.sub
  const [view, setView] = useState<Awaited<ReturnType<typeof completeCiRedirect>>>()
  const [failed, setFailed] = useState(false)
  const [storageFailed, setStorageFailed] = useState(false)
  const [retry, setRetry] = useState(0)
  const [pending] = useState(getCiConnectSession)
  const selectOrganization = useCallback(
    (organization: string) => {
      try {
        if (!userId) throw new Error('Authentication required')
        saveOrganizationSession(userId, organization)
        setStorageFailed(false)
        return true
      } catch {
        setStorageFailed(true)
        return false
      }
    },
    [userId],
  )
  const cancelInitialVerification = (event: MouseEvent<HTMLAnchorElement>) => {
    if (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey
    )
      return
    clearCiConnectSession()
    if (pending)
      void api
        .cancelCiConnect(pending.organization, pending.attempt)
        .catch(() => toast.error('Unable to confirm cancellation of the previous GitHub authorization.'))
  }
  useEffect(() => {
    let active = true
    setFailed(false)
    completeCiRedirect(api).then(
      (value) => {
        if (active) {
          selectOrganization(value.organization)
          setView(value)
        }
      },
      () => {
        if (active) setFailed(true)
      },
    )
    return () => {
      active = false
    }
  }, [api, retry, selectOrganization])
  const result = view?.result
  if (
    !storageFailed &&
    result?.id &&
    ['selection_required', 'installation_required', 'pending'].includes(result.status)
  ) {
    return <Navigate replace to={RoutePath.CI_CONNECTS + '?connect=' + encodeURIComponent(result.id)} />
  }
  return (
    <main className="mx-auto flex min-h-dvh w-full max-w-[560px] flex-col justify-center px-6 py-12 font-sans">
      <div className="space-y-5">
        {(result?.status !== 'connected' || storageFailed) && (
          <Link
            onClick={!view && !failed && retry === 0 ? cancelInitialVerification : undefined}
            className="resource-guide-link inline-flex min-h-11 items-center gap-1.5 text-body"
            to={RoutePath.CI_CONNECTS}
          >
            <ArrowLeft className="size-4" aria-hidden />
            Back to GitHub connections
          </Link>
        )}
        {view || failed ? (
          <h1 className="font-display text-page font-semibold">Connect GitHub CI</h1>
        ) : (
          <LoadingStatus title="Verifying GitHub authorization…" offerHelp />
        )}
        {storageFailed && (
          <div role="alert">
            GitHub authorization was received, but this browser could not select the original BoxLite organization. Free
            browser storage and retry.
            <AsciiButton onClick={() => view && selectOrganization(view.organization)}>
              Retry organization selection
            </AsciiButton>
          </div>
        )}
        {result?.status === 'connected' ? (
          <>
            <p role="status">GitHub connected. Listener setup: {result.listener_status}.</p>
            <CiFirstJobGuide label="Set up a job" primary context={() => <p>GitHub connected.</p>} />
            <AsciiButton
              variant="primary"
              onClick={() => {
                if (selectOrganization(view!.organization)) window.location.assign(RoutePath.CI_CONNECTS)
              }}
            >
              Continue to GitHub connections
            </AsciiButton>
          </>
        ) : (
          (view || failed) && (
            <>
              <p role="alert">
                {result?.status === 'installation_required'
                  ? 'Install the GitHub App, then try again from GitHub connections.'
                  : 'Authorization did not complete. Try again from GitHub connections.'}
              </p>
              {failed && getCiConnectSession() && (
                <AsciiButton onClick={() => setRetry((value) => value + 1)}>Retry authorization status</AsciiButton>
              )}
              <CiOrganizationRecovery />
              {result?.installation_url && (
                <a
                  className="inline-flex min-h-8 items-center underline"
                  href={result.installation_url}
                  rel="noreferrer"
                  target="_blank"
                >
                  Install GitHub App
                </a>
              )}
            </>
          )
        )}
      </div>
    </main>
  )
}
