import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import type { PostgresConnectionOptions } from 'typeorm/driver/postgres/PostgresConnectionOptions'

// A concurrent index can wait for snapshots held in any schema of the same database.
export class IndexDatabase {
  readonly name = `index_test_${randomUUID().replaceAll('-', '')}`
  private owned = false

  constructor(private readonly options: PostgresConnectionOptions = testPostgres()) {}

  async create(allowedHosts?: readonly string[]) {
    if (allowedHosts && !allowedHosts.includes(this.options.host ?? '')) {
      throw new Error('Requires loopback PostgreSQL')
    }
    await this.withAdmin(async (admin) => {
      await admin.query(`CREATE DATABASE "${this.name}"`)
      this.owned = true
    })
  }

  async drop() {
    if (!this.owned) return
    await this.withAdmin(async (admin) => {
      await admin.query(`DROP DATABASE "${this.name}"`)
      this.owned = false
    })
  }

  private async withAdmin(operation: (admin: DataSource) => Promise<void>) {
    const admin = await new DataSource(this.options).initialize()
    try {
      await operation(admin)
    } finally {
      await admin.destroy()
    }
  }
}

export function testPostgres(): PostgresConnectionOptions {
  return {
    type: 'postgres',
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database: process.env.DB_DATABASE,
  }
}

// Reject only after every concurrent startup or cleanup has finished.
export async function settleAll(tasks: Promise<unknown>[]) {
  const failures = (await Promise.allSettled(tasks)).flatMap((task) =>
    task.status === 'rejected' ? [task.reason] : [],
  )
  if (failures.length === 1) throw failures[0]
  if (failures.length) throw new AggregateError(failures, 'Concurrent database operations failed')
}

export async function closeStartupSources(startups: Promise<DataSource>[], cleanup: () => Promise<void>) {
  const results = await Promise.allSettled(startups)
  const opened = results.flatMap((result) => (result.status === 'fulfilled' ? [result.value] : []))
  try {
    await cleanup()
  } finally {
    await settleAll(opened.map((source) => source.destroy()))
  }
}
