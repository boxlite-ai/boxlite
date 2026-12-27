/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

/** Why the platform, rather than a user or an admin, started an operation. */
export enum PlatformReason {
  AUTO_STOP = 'auto_stop',
  RUNNER_DRAIN = 'runner_drain',
  BILLING_NEGATIVE = 'billing_negative',
  AUTO_DELETE = 'auto_delete',
  AUTO_RESUME = 'auto_resume',
  ORG_SUSPENSION = 'org_suspension',
  WARM_POOL = 'warm_pool',
  BOOTSTRAP = 'bootstrap',
  CI_RUNNER = 'ci_runner',
  AGENT_START = 'agent_start',
  MEMBER_JOINING = 'member_joining',
}
