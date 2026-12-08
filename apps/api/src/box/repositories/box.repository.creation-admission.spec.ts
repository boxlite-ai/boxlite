import { BoxRepository } from './box.repository'
import { BoxConflictError } from '../errors/box-conflict.error'

describe('BoxRepository creation admission', () => {
  function makeRepository(rows: Record<string, unknown>[]) {
    const query = jest.fn().mockResolvedValue([rows, rows.length])
    const repository = Object.create(BoxRepository.prototype) as BoxRepository
    const create = jest.fn((_entity, value) => value)
    const manager: Record<string, any> = { query, create }
    // set_config and the UPDATE must share one transaction/connection for the
    // lock_timeout to apply; the production code wraps them in one.
    manager.transaction = (callback: (transactionalManager: any) => unknown) => callback(manager)
    Object.assign(repository as any, {
      repository: { manager },
      boxLookupCacheInvalidationService: {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
      },
      logger: { warn: jest.fn(), log: jest.fn(), error: jest.fn(), debug: jest.fn() },
    })
    return { repository, query }
  }

  it('changes only admission columns under an expected-state guard', async () => {
    const { repository, query } = makeRepository([{ id: 'box-1', creationAdmission: 'admitted' }])

    const updated = await repository.transitionCreationAdmission('box-1', 'pending' as any, 'admitted' as any)

    expect(updated).toMatchObject({ id: 'box-1', creationAdmission: 'admitted' })
    const [lockSql, lockParameters] = query.mock.calls[0]
    expect(lockSql).toContain('set_config')
    expect(lockParameters).toEqual(['5000ms'])
    const [sql, parameters] = query.mock.calls[1]
    expect(sql).toContain('WHERE id = $1 AND "creationAdmission" = $2')
    // The ADMITTED commit refuses Boxes a concurrent delete or failure already
    // moved past recovery.
    expect(sql).toContain(`AND state NOT IN ('error', 'destroying', 'destroyed', 'archiving', 'archived')`)
    expect(sql).toContain(`AND "desiredState" <> 'destroyed'`)
    expect(sql).not.toContain('"state" =')
    expect(parameters).toEqual(['box-1', 'pending', 'admitted', null])
    // The cache invalidation runs after the commit, awaited.
    expect(repository['boxLookupCacheInvalidationService'].invalidateAndWait).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'box-1' }),
    )
  })

  it('leaves the rejection transition unguarded by terminal states', async () => {
    const { repository, query } = makeRepository([{ id: 'box-1', creationAdmission: 'rejected' }])

    await repository.transitionCreationAdmission('box-1', 'pending' as any, 'rejected' as any, 'quota')

    const [sql] = query.mock.calls[1]
    expect(sql).not.toContain('archived')
  })

  it('rejects a stale or duplicate admission transition', async () => {
    const { repository } = makeRepository([])

    await expect(
      repository.transitionCreationAdmission('box-1', 'pending' as any, 'rejected' as any, 'quota'),
    ).rejects.toBeInstanceOf(BoxConflictError)
  })

  it('excludes destroyed Boxes from the rejected compensation scan', async () => {
    const { repository } = makeRepository([])
    const getMany = jest.fn().mockResolvedValue([])
    const queryBuilder: Record<string, any> = {}
    for (const method of ['where', 'andWhere', 'orderBy', 'addOrderBy', 'take']) {
      queryBuilder[method] = jest.fn().mockReturnValue(queryBuilder)
    }
    queryBuilder.getMany = getMany
    ;(repository as any).repository.createQueryBuilder = jest.fn(() => queryBuilder)

    await repository.findRejectedForCompensation()

    expect(queryBuilder.where).toHaveBeenCalledWith('box.creationAdmission = :admission', {
      admission: 'rejected',
    })
    expect(queryBuilder.andWhere).toHaveBeenCalledWith('box.state != :destroyed', { destroyed: 'destroyed' })
    expect(queryBuilder.take).toHaveBeenCalledWith(100)
    expect(queryBuilder.andWhere).not.toHaveBeenCalledWith(
      '(box."creationAdmissionUpdatedAt", box.id) > (:afterUpdatedAt, :afterId)',
      expect.anything(),
    )
  })

  it('adds a tuple cursor when rotating the rejected scan', async () => {
    const { repository } = makeRepository([])
    const queryBuilder: Record<string, any> = {}
    for (const method of ['where', 'andWhere', 'orderBy', 'addOrderBy', 'take']) {
      queryBuilder[method] = jest.fn().mockReturnValue(queryBuilder)
    }
    queryBuilder.getMany = jest.fn().mockResolvedValue([])
    ;(repository as any).repository.createQueryBuilder = jest.fn(() => queryBuilder)

    await repository.findRejectedForCompensation(50, {
      creationAdmissionUpdatedAt: new Date('2026-01-01T00:00:00Z'),
      id: 'box-a',
    })

    expect(queryBuilder.andWhere).toHaveBeenCalledWith(
      '(box."creationAdmissionUpdatedAt", box.id) > (:afterUpdatedAt, :afterId)',
      { afterUpdatedAt: new Date('2026-01-01T00:00:00Z'), afterId: 'box-a' },
    )
    expect(queryBuilder.take).toHaveBeenCalledWith(50)
  })
})
