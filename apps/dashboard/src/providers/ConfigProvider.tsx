/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { takeSignupSource } from '@/lib/signup-attribution'
import { takeWebsiteHubspotVisitor } from '@/lib/website-visitor'
import { completeSignIn, finishLogout, isLogoutReturn, leaveSignIn, safeReturnTo } from '@/lib/auth-session'
import { isSignInEntry, isSignInHistoryReturn } from '@/lib/sign-in-history'
import { apiUrl, configQuery } from '@/hooks/queries/configQuery'
import { AsciiButton } from '@/components/ascii'
import { AccountEntryLayout } from '@/components/SetupLayout'
import LoadingFallback from '@/components/LoadingFallback'
import type { BoxliteConfiguration } from '@boxlite-ai/api-client'
import { useQuery } from '@tanstack/react-query'
import { WebStorageStateStore } from 'oidc-client-ts'
import { ReactNode, useEffect, useMemo, useRef, useState } from 'react'
import { AuthProvider, AuthProviderProps } from 'react-oidc-context'
import { ConfigContext } from '../contexts/ConfigContext'
import { MockAuthProvider } from '../mocks/MockAuthProvider'

const isMocking = import.meta.env.VITE_ENABLE_MOCKING === 'true'

type Props = {
  children: ReactNode
}

export function ConfigProvider(props: Props) {
  const [returnedFromSignIn] = useState(isSignInHistoryReturn)
  const leaving = useRef(false)
  useEffect(() => {
    function goHome() {
      if (leaving.current) return
      leaving.current = true
      leaveSignIn()
    }
    if (returnedFromSignIn) {
      goHome()
      return
    }
    const onPageShow = (event: PageTransitionEvent) => {
      if (event.persisted && isSignInEntry()) goHome()
    }
    window.addEventListener('pageshow', onPageShow)
    return () => window.removeEventListener('pageshow', onPageShow)
  }, [returnedFromSignIn])

  // A history return must not wait for configuration or initialize the provider.
  return returnedFromSignIn ? null : <LoadConfig {...props} />
}

function LoadConfig(props: Props) {
  const {
    data: config,
    errorUpdateCount,
    fetchStatus,
    refetch,
  } = useQuery({
    ...configQuery,
    placeholderData: undefined,
  })
  // A retry resets the query to pending. Keep its focused button mounted until settings arrive.
  if (!config && errorUpdateCount > 0) {
    const retrying = fetchStatus !== 'idle'
    return (
      <AccountEntryLayout
        size="compact"
        title="Dashboard couldn’t load"
        descriptionRole={retrying ? 'status' : 'alert'}
        description={
          fetchStatus === 'paused'
            ? 'Waiting for a network connection.'
            : retrying
              ? 'Loading sign-in settings…'
              : 'Sign-in settings are unavailable. Check your connection and try again.'
        }
      >
        <AsciiButton
          variant="primary"
          aria-disabled={retrying}
          aria-busy={retrying}
          className="aria-disabled:cursor-wait"
          onClick={() => {
            if (!retrying) void refetch()
          }}
        >
          Try again
        </AsciiButton>
      </AccountEntryLayout>
    )
  }
  return config ? <ConfiguredAuth config={config} {...props} /> : <LoadingFallback />
}

function ConfiguredAuth({ config, children }: Props & { config: BoxliteConfiguration }) {
  const oidcConfig: AuthProviderProps = useMemo(() => {
    return {
      authority: config.oidc.issuer,
      client_id: config.oidc.clientId,
      extraQueryParams: {
        audience: config.oidc.audience,
      },
      scope: 'openid profile email',
      redirect_uri: window.location.origin,
      staleStateAgeInSeconds: 60,
      accessTokenExpiringNotificationTimeInSeconds: 290,
      // Persist the signed-in user (with tokens) in sessionStorage so a page
      // reload restores the session instead of re-running the OIDC redirect +
      // token exchange (~1.4s on the critical path, and a full Auth0 round-trip
      // on a hard reload). Was InMemoryWebStorage in prod, which is wiped on
      // every load. sessionStorage (not localStorage) keeps the XSS exposure to
      // the tab lifetime; a 401 still clears the user via ApiClient's handler,
      // so a stale/revoked token can't get stuck.
      userStore: new WebStorageStateStore({ store: window.sessionStorage }),
      onSigninCallback: (user) => {
        if (!user) return
        if (user.profile?.sub) {
          takeSignupSource(user.profile.sub, undefined)
          takeWebsiteHubspotVisitor(user.profile.sub, undefined)
        }
        const state = user.state as { returnTo?: string } | undefined
        const targetUrl = safeReturnTo(state?.returnTo)
        completeSignIn()
        window.history.replaceState({}, '', targetUrl)
        window.dispatchEvent(new PopStateEvent('popstate'))
      },
      post_logout_redirect_uri: window.location.origin,
      matchSignoutCallback: isLogoutReturn,
      onSignoutCallback: finishLogout,
      // For IdPs (e.g. Dex) that don't advertise end_session_endpoint via discovery,
      // the API exposes a compatible endpoint and reports it here.
      ...(config.oidc.endSessionEndpoint && {
        metadataSeed: { end_session_endpoint: config.oidc.endSessionEndpoint },
      }),
    }
  }, [config])

  return (
    <ConfigContext.Provider value={{ ...config, apiUrl }}>
      {isMocking ? (
        <MockAuthProvider>{children}</MockAuthProvider>
      ) : (
        <AuthProvider {...oidcConfig}>{children}</AuthProvider>
      )}
    </ConfigContext.Provider>
  )
}
