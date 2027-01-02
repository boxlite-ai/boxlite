/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

const SERVICE_ACCOUNT = /^[a-z0-9-]+@[a-z0-9.-]+\.gserviceaccount\.com$/

/** What proves a caller is the admin service: a shared key, or the identity of a listed Google service account. */
export function adminConfig(env: NodeJS.ProcessEnv = process.env) {
  const serviceAccounts = (env.ADMIN_SERVICE_ACCOUNTS ?? '')
    .split(',')
    .map((account) => account.trim())
    .filter(Boolean)
  const invalid = serviceAccounts.find((account) => !SERVICE_ACCOUNT.test(account))
  if (invalid) throw new Error(`ADMIN_SERVICE_ACCOUNTS must list Google service account emails, got "${invalid}"`)
  if (serviceAccounts.length && !env.DASHBOARD_BASE_API_URL) {
    throw new Error('ADMIN_SERVICE_ACCOUNTS needs DASHBOARD_BASE_API_URL, the address its identities are issued for')
  }
  return { apiKey: env.ADMIN_API_KEY, serviceAccounts }
}
