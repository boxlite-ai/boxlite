/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { adminConfig } from './admin-config'

const account = 'backoffice@example-project.iam.gserviceaccount.com'
const other = 'deploy@example-project.iam.gserviceaccount.com'

describe('adminConfig', () => {
  it('reads the key and lists no service account by default', () => {
    expect(adminConfig({ ADMIN_API_KEY: 'key' })).toEqual({ apiKey: 'key', serviceAccounts: [] })
    expect(adminConfig({ ADMIN_SERVICE_ACCOUNTS: ' ' })).toEqual({ apiKey: undefined, serviceAccounts: [] })
  })

  it('reads a comma-separated list', () => {
    const environment = {
      ADMIN_SERVICE_ACCOUNTS: `${account}, ${other},`,
      DASHBOARD_BASE_API_URL: 'https://api.example.test',
    }
    expect(adminConfig(environment).serviceAccounts).toEqual([account, other])
  })

  it.each(['person@example.test', 'backoffice', `${account} ${other}`, '*@example-project.iam.gserviceaccount.com'])(
    'refuses %j, which names no service account',
    (entry) => {
      const environment = { ADMIN_SERVICE_ACCOUNTS: entry, DASHBOARD_BASE_API_URL: 'https://api.example.test' }
      expect(() => adminConfig(environment)).toThrow('ADMIN_SERVICE_ACCOUNTS')
    },
  )

  it('refuses a list without the address its identities must be issued for', () => {
    expect(() => adminConfig({ ADMIN_SERVICE_ACCOUNTS: account })).toThrow('DASHBOARD_BASE_API_URL')
  })
})
