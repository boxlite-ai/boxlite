/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { useConfig } from '@/hooks/useConfig'
import { beforeSend, posthogProxy, recordingOptions } from '@/lib/console-recording'
import { PostHogProvider } from 'posthog-js/react'
import { FC, ReactNode } from 'react'

interface PostHogProviderWrapperProps {
  children: ReactNode
}

export const PostHogProviderWrapper: FC<PostHogProviderWrapperProps> = ({ children }) => {
  const config = useConfig()

  if (!config.posthog) {
    return children
  }

  if (!config.posthog?.apiKey || !config.posthog?.host) {
    console.error('Invalid PostHog configuration')
    return children
  }

  return (
    <PostHogProvider
      apiKey={config.posthog.apiKey}
      options={{
        api_host: posthogProxy(),
        ui_host: config.posthog.host,
        // No cookie: tenant previews on other boxlite.ai subdomains could read a shared one.
        // The website's anonymous ID arrives through the `#bl_ph` hand-off instead.
        persistence: 'localStorage',
        autocapture: false,
        capture_pageview: false,
        capture_pageleave: false,
        // Unload beacons cannot carry the relay's authorization or error-format headers.
        disable_beacon: true,
        // Send website aliases before the recording hook installs relay headers.
        request_batching: false,
        opt_out_capturing_by_default: true,
        ...recordingOptions,
        capture_exceptions: false,
        capture_performance: false,
        disable_external_dependency_loading: true,
        disable_surveys: true,
        disable_product_tours: true,
        disable_web_experiments: true,
        save_referrer: false,
        store_google: false,
        // useConsoleRecording enables replay and error reports after checking scoped preferences.
        before_send: beforeSend,
      }}
    >
      {children}
    </PostHogProvider>
  )
}
