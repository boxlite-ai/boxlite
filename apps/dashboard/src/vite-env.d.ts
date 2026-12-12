/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

/// <reference types="vite/client" />

declare module '*.png' {
  const content: string
  export default content
}

interface ImportMetaEnv {
  readonly VITE_API_URL: string
}

interface ImportMeta {
  readonly env: ImportMetaEnv
}

// posthog-js ships these extension bundles without type declarations; importing one registers it.
declare module 'posthog-js/dist/posthog-recorder'
declare module 'posthog-js/dist/exception-autocapture'
