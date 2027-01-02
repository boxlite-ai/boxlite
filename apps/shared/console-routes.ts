/**
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

/**
 * Enum for all route paths in the application
 * Use this for consistent route references across the app
 */
export enum RoutePath {
  // Main routes
  LANDING = '/',
  LOGOUT = '/logout',
  /** Shareable coupon link; see pages/Redeem.tsx. */
  REDEEM = '/redeem',
  DASHBOARD = '/dashboard',
  DOCS = '/docs',
  SLACK = '/slack',

  // Dashboard sub-routes
  KEYS = '/dashboard/keys',
  AGENTS = '/dashboard/agents',
  AGENT_START = '/dashboard/agents/starting/:startId',
  AGENT_DETAILS = '/dashboard/agents/:boxId/:agentId',
  /** Personal: the subscriptions a person's agents use. */
  AGENT_ACCOUNTS = '/dashboard/agent-accounts',
  BOXES = '/dashboard/boxes',
  APPS = '/dashboard/apps',
  APP_DETAILS = '/dashboard/apps/:appId',
  QUICKSTART = '/dashboard/quickstart',
  WELCOME = '/dashboard/welcome',
  BILLING = '/dashboard/billing',
  PRICING = '/dashboard/pricing',
  IMAGES = '/dashboard/images',
  CI = '/dashboard/ci',
  CI_CONNECTS = '/dashboard/ci/connects',

  CHECKPOINTS = '/dashboard/checkpoints',
  /** Registries live under Images, as they do in the API. The old top-level path redirects here. */
  IMAGE_REGISTRIES = '/dashboard/images/registries',
  REGISTRIES = '/dashboard/registries',
  VOLUMES = '/dashboard/volumes',
  DOMAINS = '/dashboard/domains',
  SECRETS = '/dashboard/secrets',
  LIMITS = '/dashboard/limits',
  BILLING_SPENDING = '/dashboard/billing/spending',
  /** Parent of BILLING_PLAN_CHANGE. Carries no id of its own, so it only redirects. */
  BILLING_PLAN = '/dashboard/billing/plan',
  /** Confirming a switch to `:planId`. Cancelling a subscription outright is not
   *  reachable here — it takes a null plan id, which this segment cannot carry. */
  BILLING_PLAN_CHANGE = '/dashboard/billing/plan/:planId',
  BILLING_WALLET = '/dashboard/billing/wallet',
  MEMBERS = '/dashboard/members',
  ROLES = '/dashboard/roles',
  SETTINGS = '/dashboard/settings',
  ONBOARDING = '/dashboard/onboarding',
  AUDIT = '/dashboard/audit',
  REGIONS = '/dashboard/regions',
  RUNNERS = '/dashboard/runners',
  EXPERIMENTAL = '/dashboard/experimental',

  // User routes
  PRIVACY = '/dashboard/user/privacy',
  USER_INVITATIONS = '/dashboard/user/invitations',

  // Webhooks
  WEBHOOKS = '/dashboard/webhooks',
  WEBHOOK_ENDPOINT_DETAILS = '/dashboard/webhooks/:endpointId',
  // Images
  /** `:idOrRef` is a catalog id, or a curated image's short name — neither carries a slash. */
  IMAGE_DETAILS = '/dashboard/images/:idOrRef',

  // Boxes
  BOX_DETAILS = '/dashboard/boxes/:boxId',
  BOX_TERMINAL = '/dashboard/boxes/:boxId/terminal',
  BOX_METRICS = '/dashboard/boxes/:boxId/metrics',
  BOX_LOGS = '/dashboard/boxes/:boxId/logs',
  BOX_AUDIT = '/dashboard/boxes/:boxId/audit',

  // Email verification
  EMAIL_VERIFY = '/dashboard/organization/:organizationId/verify-email/:email/:token',
}

/**
 * Returns only the path segment for dashboard sub-routes
 * Useful for nested routes under the dashboard
 */
export const getRouteSubPath = (path: RoutePath): string => {
  return path.replace('/dashboard/', '')
}
