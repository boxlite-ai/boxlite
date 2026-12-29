import { DataSource } from 'typeorm'
import { closeStartupSources, IndexDatabase, settleAll } from '../../test/index-database'

describe('concurrent index test database', () => {
  afterEach(() => jest.restoreAllMocks())

  function mockAdmin() {
    const admin = new DataSource({ type: 'postgres' })
    const query = jest.spyOn(admin, 'query').mockResolvedValue([])
    const destroy = jest.spyOn(admin, 'destroy').mockResolvedValue()
    const initialize = jest.spyOn(DataSource.prototype, 'initialize').mockResolvedValue(admin)
    return { query, destroy, initialize }
  }

  it('rejects nonlocal registry setup before opening the admin connection', async () => {
    const { initialize } = mockAdmin()
    const database = new IndexDatabase({ type: 'postgres', host: 'other.invalid' })
    await expect(database.create(['localhost', '127.0.0.1'])).rejects.toThrow('loopback')
    await database.drop()
    expect(initialize).not.toHaveBeenCalled()
  })

  it('never drops a database when creation failed', async () => {
    const { query, destroy } = mockAdmin()
    const database = new IndexDatabase()
    query.mockRejectedValueOnce(new Error('already exists'))
    await expect(database.create()).rejects.toThrow('already exists')
    await database.drop()
    expect(query).toHaveBeenCalledTimes(1)
    expect(query).toHaveBeenCalledWith(`CREATE DATABASE "${database.name}"`)
    expect(destroy).toHaveBeenCalledTimes(1)
  })

  it('closes the admin after a failed drop and retains ownership for retry', async () => {
    const { query, destroy } = mockAdmin()
    const database = new IndexDatabase()
    await database.create()
    query.mockRejectedValueOnce(new Error('busy'))
    await expect(database.drop()).rejects.toThrow('busy')
    expect(destroy).toHaveBeenCalledTimes(2)
    await database.drop()
    await database.drop()
    expect(query).toHaveBeenCalledTimes(3)
    expect(query).toHaveBeenLastCalledWith(`DROP DATABASE "${database.name}"`)
    expect(destroy).toHaveBeenCalledTimes(3)
  })

  it('waits for a late sibling and closes it even when startup and schema cleanup fail', async () => {
    const late = new DataSource({ type: 'postgres' })
    const destroy = jest.spyOn(late, 'destroy').mockResolvedValue()
    const failed = Promise.reject(new Error('startup'))
    let finish!: (db: DataSource) => void
    const pending = new Promise<DataSource>((resolve) => {
      finish = resolve
    })
    const startups = [failed, pending]
    const cleanup = jest.fn().mockRejectedValue(new Error('schema'))
    const teardown = closeStartupSources(startups, cleanup)
    const starting = settleAll(startups)
    await new Promise((resolve) => setImmediate(resolve))
    expect(cleanup).not.toHaveBeenCalled()
    finish(late)
    await expect(starting).rejects.toThrow('startup')
    await expect(teardown).rejects.toThrow('schema')
    expect(destroy).toHaveBeenCalledTimes(1)
  })
})
