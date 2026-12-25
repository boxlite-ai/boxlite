// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { randomUUID } from 'node:crypto'
import { DataSource, type QueryRunner } from 'typeorm'
import { BoxLastActivity } from '../../box/entities/box-last-activity.entity'
import { Box } from '../../box/entities/box.entity'
import { AgentIndex } from '../../boxlite-rest/agent-console'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { AgentConsole1798000000000 } from './1798000000000-agent-console-migration'
import { AddBoxOwner1798200000000 } from './1798200000000-add-box-owner-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `box_owner_${process.pid}_${randomUUID().replaceAll('-', '')}`

describeIfDatabase('AddBoxOwner1798200000000 real PostgreSQL', () => {
  const org = randomUUID()
  const migration = new AddBoxOwner1798200000000()
  let db: DataSource
  let runner: QueryRunner

  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Box, BoxLastActivity],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    // The table as it was before this migration, with a Box in it.
    runner = db.createQueryRunner()
    await runner.query('ALTER TABLE "box" DROP COLUMN "owner_id"')
    await runner.query(
      'INSERT INTO "box" ("id","name","organizationId","region","osUser","authToken") VALUES ($1,$1,$2,$3,$4,$1)',
      ['shared', org, 'us', 'boxlite'],
    )
    await migration.up(runner)
    await migration.up(runner)
    await new AgentConsole1798000000000().up(runner)
  })
  afterAll(async () => {
    if (!db?.isInitialized) return
    await runner?.release()
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  })

  const revert = async () => {
    await runner.startTransaction()
    try {
      await migration.down(runner)
      await runner.commitTransaction()
    } catch (error) {
      await runner.rollbackTransaction()
      throw error
    }
  }

  it('keeps existing Boxes shared, lists private agents only for their owner, and never reopens a private Box', async () => {
    const boxes = db.getRepository(Box)
    expect((await boxes.findOneByOrFail({ id: 'shared' })).ownerId).toBeNull()

    const secret = Object.assign(new Box('us', 'secret'), { organizationId: org, osUser: 'boxlite', ownerId: 'ana' })
    await boxes.save(secret)
    expect((await boxes.findOneByOrFail({ id: secret.id })).ownerId).toBe('ana')
    for (const [box, agent] of [
      ['shared', 'ses_shared'],
      [secret.id, 'ses_secret'],
    ])
      await runner.query(
        'INSERT INTO console_agent(org_id,box_id,agent_id,provider,created_by) VALUES ($1,$2,$3,$4,$5)',
        [org, box, agent, 'opencode', 'ana'],
      )

    const agentsOf = async (user: string) =>
      (await new AgentIndex(db).list(org, user)).items.map((item: { agent_id: string }) => item.agent_id).sort()
    expect(await agentsOf('ana')).toEqual(['ses_secret', 'ses_shared'])
    expect(await agentsOf('ben')).toEqual(['ses_shared'])

    await expect(revert()).rejects.toThrow('Delete every private Box')
    await runner.query('DELETE FROM "box" WHERE "id" = $1', [secret.id])

    // A start that is still saving its private Box when the check runs.
    const start = db.createQueryRunner()
    try {
      await start.startTransaction()
      await start.manager.save(Object.assign(new Box('us', 'late'), secret, { id: 'late', name: 'late' }))
      const reverting = expect(revert()).rejects.toThrow('Delete every private Box')
      const waiting = () =>
        db.query(`SELECT 1 FROM pg_locks WHERE NOT granted AND relation = to_regclass($1)`, [`"${schema}"."box"`])
      while (!(await waiting()).length) await new Promise((resolve) => setTimeout(resolve, 20))
      await start.commitTransaction()
      await reverting
    } finally {
      await start.release()
    }
    await runner.query(`DELETE FROM "box" WHERE "id" = 'late'`)
    await revert()
    const columns = await runner.query(
      `SELECT 1 FROM information_schema.columns WHERE table_schema = $1 AND table_name = 'box' AND column_name = 'owner_id'`,
      [schema],
    )
    expect(columns).toEqual([])
  })
})
