/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

// Runner job-status updates call pg_input_is_valid, which PostgreSQL 16 introduced.
export const MIN_POSTGRES_VERSION_NUM = 16_0000

export class UnsupportedPostgresVersionError extends Error {
  constructor(readonly serverVersionNum: string) {
    super(
      `PostgreSQL 16 or later is required, but server_version_num is ${serverVersionNum}; ` +
        'runner job-status updates use pg_input_is_valid',
    )
    this.name = 'UnsupportedPostgresVersionError'
  }
}

/**
 * Refuses to start on a server that cannot run the API's SQL, instead of failing
 * the first runner job-status callback after startup.
 */
export async function assertPostgresVersion(database: { query(sql: string): Promise<unknown> }): Promise<void> {
  const [row] = (await database.query(`SELECT current_setting('server_version_num')::int AS version`)) as [
    { version: number },
  ]
  if (!Number.isInteger(row?.version) || row.version < MIN_POSTGRES_VERSION_NUM) {
    throw new UnsupportedPostgresVersionError(String(row?.version))
  }
}
