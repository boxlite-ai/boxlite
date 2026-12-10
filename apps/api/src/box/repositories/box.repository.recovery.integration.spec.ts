/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { BOX_CREATE_TIMEOUT_ERROR_REASON } from '../constants/box.constants'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxRepository } from './box.repository'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schemaName = `box_recovery_${process.pid}_${randomUUID().replaceAll('-', '')}`
const organizationId = '00000000-0000-4000-8000-0000000000ff'

function erroredBox(name: string, overrides: Partial<Box> = {}): Box {
  const box = new Box('us', name)
  box.organizationId = organizationId
  box.osUser = 'boxlite'
  box.state = BoxState.ERROR
  box.desiredState = BoxDesiredState.STARTED
  box.pending = false
  Object.assign(box, overrides)
  return box
}

describeIfDatabase('BoxRepository create recovery (integration, real Postgres)', () => {
  let dataSource: DataSource
  let boxes: Repository<Box>
  let repository: BoxRepository
  let ownsSchema = false

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema: schemaName,
      entities: [Box, BoxLastActivity],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      synchronize: false,
      // TypeORM creates the enum types inside `schema` but copies partial-index
      // predicates into CREATE INDEX verbatim, so box_active_only_idx's
      // `::box_state_enum` cast arrives unqualified and would resolve against
      // the default search_path instead of this run's schema. Putting the schema
      // on the search_path is what lets synchronize() build that index here.
      extra: { options: `-c search_path=${schemaName},public` },
    }).initialize()

    await dataSource.query(`CREATE SCHEMA "${schemaName}"`)
    ownsSchema = true
    await dataSource.synchronize()
    boxes = dataSource.getRepository(Box)
    repository = new BoxRepository(
      dataSource,
      { emit: jest.fn() } as any,
      {
        invalidate: jest.fn(),
        invalidateOrgId: jest.fn(),
      } as any,
    )
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) {
      return
    }

    try {
      if (ownsSchema) {
        await dataSource.query(`DROP SCHEMA IF EXISTS "${schemaName}" CASCADE`)
      }
    } finally {
      await dataSource.destroy()
    }
  })

  beforeEach(async () => {
    await dataSource.query(`DELETE FROM "${schemaName}"."box_last_activity"`)
    await dataSource.query(`DELETE FROM "${schemaName}"."box"`)
  })

  it('recovers a create-timeout ERROR box in the guarded statement and opens its activity', async () => {
    const box = erroredBox('timeout', {
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      recoverable: true,
      runnerId: '00000000-0000-4000-8000-000000000001',
    })
    await boxes.insert(box)

    const recovered = await repository.recoverFromCreateTimeout(box.id, '2.4.1')

    expect(recovered).toMatchObject({ id: box.id, state: BoxState.STARTED, pending: false, errorReason: null })
    const persisted = await boxes.findOneByOrFail({ id: box.id })
    expect(persisted).toMatchObject({
      state: BoxState.STARTED,
      errorReason: null,
      daemonVersion: '2.4.1',
      // The rescue retires the error markers: no stale recoverability claim
      // outlives the STARTED transition.
      recoverable: false,
      runnerReported: false,
    })
    // The STARTED transition opens the usage period, so the activity row lands.
    expect(await dataSource.getRepository(BoxLastActivity).findOneBy({ boxId: box.id })).not.toBeNull()
  })

  it('answers null for a create-timeout rescue when the error reason moved on', async () => {
    const box = erroredBox('reassigned-reason', {
      errorReason: 'Failed to create box',
      runnerId: '00000000-0000-4000-8000-000000000001',
    })
    await boxes.insert(box)

    await expect(repository.recoverFromCreateTimeout(box.id)).resolves.toBeNull()
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.ERROR)
  })

  // A commercially rejected Box never held a quota slot, and starting it here
  // would count one (HEXISTS on an absent reservation answers
  // BoxConflictError); its rejection is final, so neither rescue may start it.
  it('answers null for both rescues when the ERROR box was commercially rejected', async () => {
    const box = erroredBox('rejected-rescue', {
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      creationAdmission: BoxCreationAdmission.REJECTED,
      runnerId: '00000000-0000-4000-8000-000000000001',
    })
    await boxes.insert(box)

    await expect(repository.recoverFromCreateTimeout(box.id)).resolves.toBeNull()
    await expect(repository.recoverFromReconciliationError(box.id)).resolves.toBeNull()

    const persisted = await boxes.findOneByOrFail({ id: box.id })
    expect(persisted.state).toBe(BoxState.ERROR)
    expect(persisted.creationAdmission).toBe(BoxCreationAdmission.REJECTED)
  })

  it('recovers a reconciliation-marked ERROR box whose CREATE_BOX job finished late', async () => {
    // The sync error write's shape: ERROR, create intent, the words kept as
    // the control plane's (`runnerReported` false, no recoverability claim),
    // pending cleared by the invariant.
    const box = erroredBox('reconciliation', {
      errorReason: 'connect ECONNREFUSED 10.0.0.8:443',
      recoverable: false,
      runnerReported: false,
      runnerId: '00000000-0000-4000-8000-000000000002',
    })
    await boxes.insert(box)

    const recovered = await repository.recoverFromReconciliationError(box.id)

    expect(recovered).toMatchObject({ id: box.id, state: BoxState.STARTED, pending: false, errorReason: null })
    expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({
      state: BoxState.STARTED,
      recoverable: false,
      runnerReported: false,
    })
  })

  it('answers null for a reconciliation rescue on an error the runner reported', async () => {
    // The runner's own report copied to the row, its recoverable claim intact:
    // even a recoverable-looking failure is the runner's words, and the
    // guarded statement must not start billing for a create the runner said
    // failed.
    const box = erroredBox('runner-failure', {
      errorReason: 'Failed to pull image quay.io/acme/app: registry refused the pull',
      recoverable: true,
      runnerReported: true,
      runnerId: '00000000-0000-4000-8000-000000000002',
    })
    await boxes.insert(box)

    await expect(repository.recoverFromReconciliationError(box.id)).resolves.toBeNull()
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.ERROR)
  })

  // A gateway's JSON body records the same marker shape as any other
  // control-plane failure — `runnerReported` false, no recoverability claim:
  // its words are not the runner's, so a CREATE_BOX job that still finished
  // outlives it exactly as a transport failure does.
  it('recovers an ERROR row whose JSON failure was a gateway body, not a runner report', async () => {
    const box = erroredBox('gateway-json', {
      errorReason: '{"error":"bad gateway"}',
      recoverable: false,
      runnerReported: false,
      runnerId: '00000000-0000-4000-8000-000000000002',
    })
    await boxes.insert(box)

    expect(await repository.recoverFromReconciliationError(box.id)).toMatchObject({ state: BoxState.STARTED })
  })

  it('answers null for a reconciliation rescue when the intent moved to destroy', async () => {
    const box = erroredBox('destroy-intent', {
      errorReason: 'connect ECONNREFUSED 10.0.0.8:443',
      recoverable: false,
      desiredState: BoxDesiredState.DESTROYED,
      runnerId: '00000000-0000-4000-8000-000000000002',
    })
    await boxes.insert(box)

    await expect(repository.recoverFromReconciliationError(box.id)).resolves.toBeNull()
    expect((await boxes.findOneByOrFail({ id: box.id })).state).toBe(BoxState.ERROR)
  })

  describe('failCreateBox', () => {
    function creatingBox(name: string, overrides: Partial<Box> = {}): Box {
      const box = new Box('us', name)
      box.organizationId = organizationId
      box.osUser = 'boxlite'
      box.state = BoxState.CREATING
      box.desiredState = BoxDesiredState.STARTED
      box.pending = true
      box.runnerId = '00000000-0000-4000-8000-000000000001'
      Object.assign(box, overrides)
      return box
    }

    const failUpdate = {
      state: BoxState.ERROR,
      errorReason: 'image pull failed',
      recoverable: true,
      runnerReported: true,
    }

    it('fails a still-creating box of the job runner and reports the previous state', async () => {
      const box = creatingBox('fail-hit')
      await boxes.insert(box)

      const failed = await repository.failCreateBox(box.id, '00000000-0000-4000-8000-000000000001', failUpdate)

      expect(failed).toMatchObject({
        id: box.id,
        state: BoxState.ERROR,
        pending: false,
        errorReason: 'image pull failed',
        recoverable: true,
        runnerReported: true,
      })
      // The ERROR write stamps the box's last activity exactly as the
      // optimistic update it replaced did.
      expect(await dataSource.getRepository(BoxLastActivity).findOneBy({ boxId: box.id })).not.toBeNull()
    })

    // The guard pins the intended outcome: a row another writer already
    // recovered to STARTED matches nothing and keeps its state, whatever the
    // late FAILED delivery carries.
    it('answers null without overwriting a box recovered to STARTED', async () => {
      const box = creatingBox('fail-after-recovery', { state: BoxState.STARTED, pending: false, errorReason: null })
      await boxes.insert(box)

      await expect(
        repository.failCreateBox(box.id, '00000000-0000-4000-8000-000000000001', failUpdate),
      ).resolves.toBeNull()

      const persisted = await boxes.findOneByOrFail({ id: box.id })
      expect(persisted).toMatchObject({ state: BoxState.STARTED, pending: false, errorReason: null })
    })

    it('answers null and leaves the row creating when the job runner no longer owns the box', async () => {
      const box = creatingBox('fail-runner-moved')
      await boxes.insert(box)

      await expect(
        repository.failCreateBox(box.id, '00000000-0000-4000-8000-000000000002', failUpdate),
      ).resolves.toBeNull()

      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ state: BoxState.CREATING, pending: true })
    })

    it('answers null when the desired state already moved off STARTED', async () => {
      const box = creatingBox('fail-destroy-intent', { desiredState: BoxDesiredState.DESTROYED })
      await boxes.insert(box)

      await expect(
        repository.failCreateBox(box.id, '00000000-0000-4000-8000-000000000001', failUpdate),
      ).resolves.toBeNull()

      expect(await boxes.findOneByOrFail({ id: box.id })).toMatchObject({ state: BoxState.CREATING, pending: true })
    })
  })
})
