/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { takeSignupSource } from '@/lib/signup-attribution'
import { completeSignIn, finishLogout, isLogoutReturn, safeReturnTo } from '@/lib/auth-session'
import { queryKeys } from '@/hooks/queries/queryKeys'
import { BoxliteConfiguration } from '@boxlite-ai/api-client'
import { useSuspenseQuery } from '@tanstack/react-query'
import { WebStorageStateStore } from 'oidc-client-ts'
import { ReactNode, useMemo } from 'react'
import { AuthProvider, AuthProviderProps } from 'react-oidc-context'
import { ConfigContext } from '../contexts/ConfigContext'
import { MockAuthProvider } from '../mocks/MockAuthProvider'

/*
 * Where the control plane is called, and why the two branches differ.
 *
 * A stage supplies `VITE_BASE_API_URL` — the container replaces the token at
 * boot from `DASHBOARD_BASE_API_URL` — and that is the control plane's own
 * origin, `api.<domain>`. The balancer puts the container's `/api` prefix back
 * on that hostname, so routes are appended to it directly.
 *
 * Without it the dashboard is talking to an API on its own origin, which is
 * `vite dev` and `boxlite serve`. Nothing rewrites there, and the container
 * still mounts every route under `/api`, so this is the one case that adds it.
 */
const apiUrl = import.meta.env.VITE_BASE_API_URL || `${window.location.origin}/api`
const isMocking = import.meta.env.VITE_ENABLE_MOCKING === 'true'

type Props = {
  children: ReactNode
}

export function ConfigProvider(props: Props) {
  const { data: config } = useSuspenseQuery({
    queryKey: queryKeys.config.all,
    queryFn: async ({ signal }) => {
      const res = await fetch(`${apiUrl}/config`, { signal })
      if (!res.ok) {
        throw res
      }
      return res.json() as Promise<BoxliteConfiguration>
    },
    // App config (OIDC issuer, feature flags, domains) is fixed for a deploy.
    // Keep it fresh for ordinary navigation; registration explicitly refreshes it.
    staleTime: Infinity,
    gcTime: Infinity,
  })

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
        if (user.profile?.sub) takeSignupSource(user.profile.sub, undefined)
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
        <MockAuthProvider>{props.children}</MockAuthProvider>
      ) : (
        <AuthProvider {...oidcConfig}>{props.children}</AuthProvider>
      )}
    </ConfigContext.Provider>
  )
}
