/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import {
  assertPostgresVersion,
  MIN_POSTGRES_VERSION_NUM,
  UnsupportedPostgresVersionError,
} from './postgres-version.util'

const server = (version: unknown) => ({ query: jest.fn().mockResolvedValue([{ version }]) })

describe('assertPostgresVersion', () => {
  it('accepts PostgreSQL 16 and later', async () => {
    await expect(assertPostgresVersion(server(16_0001))).resolves.toBeUndefined()
    await expect(assertPostgresVersion(server(17_0010))).resolves.toBeUndefined()
    expect(MIN_POSTGRES_VERSION_NUM).toBe(16_0000)
  })

  it('refuses an older server with its version in the message', async () => {
    const database = server(15_0014)
    await expect(assertPostgresVersion(database)).rejects.toThrow(new UnsupportedPostgresVersionError('150014'))
    expect(database.query).toHaveBeenCalledWith("SELECT current_setting('server_version_num')::int AS version")
  })

  it('refuses a server that does not report a version', async () => {
    await expect(assertPostgresVersion(server(undefined))).rejects.toThrow(UnsupportedPostgresVersionError)
    await expect(assertPostgresVersion(server('NaN'))).rejects.toThrow(UnsupportedPostgresVersionError)
  })
})
