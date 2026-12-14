/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ConflictException } from '@nestjs/common'
import { BoxRepository } from './box.repository'
import { Box } from '../entities/box.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'

const proxyHost = 'registry-proxy.test'
const orgId = '00000000-0000-4000-8000-000000000001'

function makeBox(image: string): Box {
  const box = Object.create(Box.prototype) as Box
  Object.assign(box, {
    id: 'boxcredins01',
    organizationId: orgId,
    name: 'cred-insert',
    osUser: 'boxlite',
    state: BoxState.UNKNOWN,
    desiredState: BoxDesiredState.STARTED,
    pending: true,
    image,
  })
  return box
}

function makeRepository(
  rows: Array<{ id: string }>,
  boxColumns: Array<{ databaseName: string; default?: unknown }> = [{ databaseName: 'autoStop', default: 0 }],
) {
  // pg answers a SELECT-command statement with the bare rows array (only
  // UPDATE/DELETE wrap rows and rowCount in a tuple), which is the shape the
  // single-statement insert reads.
  const query = jest.fn().mockResolvedValue(rows)
  const getQueryAndParameters = jest
    .fn()
    .mockResolvedValue([
      'INSERT INTO "box"("id","organizationId","name","autoStop") VALUES ($1, $2, $3, DEFAULT) RETURNING "id","createdAt"',
      ['boxcredins01', orgId, 'cred-insert'],
    ])
  const queryBuilder = {
    insert: () => queryBuilder,
    into: () => queryBuilder,
    values: () => queryBuilder,
    returning: () => queryBuilder,
    getQueryAndParameters,
  }
  const boxMetadata = { columns: boxColumns }
  const manager = {
    query,
    createQueryBuilder: jest.fn(() => queryBuilder),
    connection: { getMetadata: jest.fn(() => boxMetadata) },
  }
  const transaction = jest.fn()
  const repository = Object.create(BoxRepository.prototype) as BoxRepository
  Object.assign(repository, {
    dataSource: { manager, transaction },
    repository: { manager },
    creationQuota: undefined,
    logger: { warn: jest.fn(), log: jest.fn(), error: jest.fn(), debug: jest.fn() },
    // The write-through bookkeeping around the insert is not this spec's subject.
    invalidateLookupCacheOnInsert: jest.fn(),
    afterBoxWrite: jest.fn().mockResolvedValue(undefined),
  })
  return { repository, query, transaction, getQueryAndParameters }
}

describe('BoxRepository proxy insert fast path', () => {
  const oldProxyHost = process.env.REGISTRY_PROXY_HOST

  afterEach(() => {
    if (oldProxyHost === undefined) delete process.env.REGISTRY_PROXY_HOST
    else process.env.REGISTRY_PROXY_HOST = oldProxyHost
  })

  it('folds the credential lock into one statement instead of a transaction', async () => {
    process.env.REGISTRY_PROXY_HOST = proxyHost
    const box = makeBox(`${proxyHost}/${orgId}/ghcr.io/acme/app:1`)
    const { repository, query, transaction } = makeRepository([{ id: 'boxcredential' }])

    await repository.insert(box, undefined)

    expect(transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    const [sql] = query.mock.calls[0]
    expect(sql).toContain('FOR SHARE NOWAIT')
    expect(sql).toContain('starts_with(')
    expect(sql).toContain('INSERT INTO box_last_activity')
    // The DEFAULT token maps back to its metadata default parameter.
    expect(sql).toContain('SELECT $1, $2, $3, $4')
    // The routed image, host and repo path ride with the insert parameters.
    expect(query.mock.calls[0][1]).toEqual(['boxcredins01', orgId, 'cred-insert', 0, orgId, 'ghcr.io', 'acme/app/'])
  })

  it('rejects the insert when the credential vanished before the statement', async () => {
    process.env.REGISTRY_PROXY_HOST = proxyHost
    const box = makeBox(`${proxyHost}/${orgId}/ghcr.io/acme/app:1`)
    const { repository } = makeRepository([])

    await expect(repository.insert(box, undefined)).rejects.toThrow(
      new ConflictException('Registry credential was removed during box creation; retry the request') as never,
    )
  })

  it('maps the lock timeout to the removal conflict', async () => {
    process.env.REGISTRY_PROXY_HOST = proxyHost
    const box = makeBox(`${proxyHost}/${orgId}/ghcr.io/acme/app:1`)
    const { repository, query } = makeRepository([{ id: 'boxcredential' }])
    query.mockRejectedValueOnce({ code: '55P03' })

    await expect(repository.insert(box, undefined)).rejects.toThrow(
      new ConflictException('Registry credential is being removed; retry box creation') as never,
    )
  })

  it('keeps the callback-free fast path for an unrouted image', async () => {
    delete process.env.REGISTRY_PROXY_HOST
    const box = makeBox('ghcr.io/acme/app:1')
    const { repository, query, transaction } = makeRepository([{ id: 'boxcredential' }])

    await repository.insert(box, undefined)

    expect(transaction).not.toHaveBeenCalled()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query.mock.calls[0][0]).not.toContain('FOR SHARE NOWAIT')
  })

  it('keeps the bounded transactional path when a box limit applies', async () => {
    process.env.REGISTRY_PROXY_HOST = proxyHost
    const box = makeBox(`${proxyHost}/${orgId}/ghcr.io/acme/app:1`)
    const { repository, transaction, query } = makeRepository([{ id: 'boxcredins01' }])
    transaction.mockResolvedValue(undefined)

    await repository.insert(box, 10)

    expect(transaction).toHaveBeenCalled()
    expect(query).not.toHaveBeenCalled()
  })

  it('passes prefix metacharacters through to starts_with unescaped', async () => {
    process.env.REGISTRY_PROXY_HOST = proxyHost
    const box = makeBox(`${proxyHost}/${orgId}/ghcr.io/acme_x/app:1`)
    const { repository, query } = makeRepository([{ id: 'boxcredential' }])

    await repository.insert(box, undefined)

    const [sql, parameters] = query.mock.calls[0]
    // starts_with, never LIKE: a stored prefix's metacharacters (the
    // prefix-shape check constrains shape, not charset) stay literal data,
    // which is what keeps the SQL predicate equal to matchingCredential()'s
    // String.startsWith on every prefix the prefix-shape check allows.
    expect(sql).toContain('starts_with(')
    expect(sql).not.toContain('LIKE')
    expect(parameters).toContain('acme_x/app/')
  })

  it('fails loudly when an undefined column default is an SQL expression', async () => {
    process.env.REGISTRY_PROXY_HOST = proxyHost
    const box = makeBox(`${proxyHost}/${orgId}/ghcr.io/acme/app:1`)
    // Binding the expression text as a parameter would write its literal
    // string into the row, so the gate refuses instead.
    const { repository, query } = makeRepository(
      [{ id: 'boxcredins01' }],
      [{ databaseName: 'autoStop', default: 'NOW()' }],
    )

    await expect(repository.insert(box, undefined)).rejects.toThrow(
      'Box insert gating cannot bind the SQL-expression default of column autoStop',
    )
    expect(query).not.toHaveBeenCalled()
  })
})
