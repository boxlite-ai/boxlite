import { BoxRepository } from './box.repository'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'

function fixture() {
  const box = {
    id: 'box1',
    name: 'box1',
    organizationId: 'org1',
    runnerId: 'runner1',
    state: BoxState.STARTED,
    desiredState: BoxDesiredState.STARTED,
    outboundEnabled: true,
    outboundAllowNet: ['old.example'],
  }
  // replaceOutbound persists through a queryBuilder update carrying the
  // DB-monotonic updatedAt stamp and reads the stamp back from RETURNING.
  const setValues: Array<Record<string, unknown>> = []
  const execute = jest.fn().mockResolvedValue({
    affected: 1,
    raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }],
  })
  const builder = {
    update: () => builder,
    set: jest.fn((values: Record<string, unknown>) => {
      setValues.push(values)
      return builder
    }),
    where: () => builder,
    returning: () => builder,
    execute,
  }
  const manager = {
    query: jest.fn().mockResolvedValue(undefined),
    findOne: jest.fn().mockResolvedValue(box),
    createQueryBuilder: jest.fn(() => builder),
  }
  const transaction = jest.fn(async (fn) => fn(manager))
  const cache = {
    invalidate: jest.fn(),
    invalidateAndWait: jest.fn().mockResolvedValue(undefined),
    invalidateAuthToken: jest.fn(),
  }
  const repository = new BoxRepository(
    {
      getRepository: () => ({ manager: { transaction } }),
    } as any,
    {} as any,
    cache as any,
  )
  return { repository, manager, box, setValues, execute, builder, cache, transaction }
}

describe('outbound policy persistence', () => {
  it.each([
    ['enabled', 0],
    ['enabled', 1],
    ['disabled', 0],
    ['disabled', 1],
  ] as const)('checks Runtime clear space after %s (%i bytes over)', async (mode, over) => {
    const { repository, box, execute } = fixture()
    box.outboundAllowNet = Array(4092).fill('a.example.org')
    const previous = { mode: 'enabled', allow_net: box.outboundAllowNet }
    const clearSize = () => Buffer.byteLength(JSON.stringify({ ...previous, deny_net: [] }))
    box.outboundAllowNet[0] += 'x'.repeat(65536 + over - clearSize())
    expect(clearSize()).toBe(65536 + over)
    expect(Buffer.byteLength(JSON.stringify({ outbound: previous }))).toBeLessThanOrEqual(65536)
    const apply = jest.fn().mockResolvedValue(undefined)
    execute.mockRejectedValueOnce(new Error('save failed'))
    const policy = { mode, allow_net: mode === 'enabled' ? ['allowed.example'] : [] }
    const result = repository.replaceOutbound('box1', 'org1', policy, apply)
    await expect(result).rejects.toThrow(over ? 'live policy is uncertain' : 'save failed')
    expect(apply).toHaveBeenCalledTimes(over ? 1 : 2)
    expect(box.outboundAllowNet).toEqual(previous.allow_net)
    if (!over) expect(apply).toHaveBeenLastCalledWith(box, previous)
  })

  it.each(['enabled', 'disabled'] as const)('does not replay an oversized predecessor after %s', async (mode) => {
    const { repository, box, execute } = fixture()
    const installed = Array(18000).fill('api.example.com')
    box.outboundAllowNet = installed
    const apply = jest.fn().mockResolvedValue(undefined)
    const policy = { mode, allow_net: mode === 'enabled' ? ['allowed.example'] : [] }
    execute.mockRejectedValueOnce(new Error('save failed'))
    await expect(repository.replaceOutbound('box1', 'org1', policy, apply)).rejects.toThrow('live policy is uncertain')
    expect(apply).toHaveBeenCalledTimes(1)
    expect(apply).toHaveBeenCalledWith(box, policy)
    expect(box.outboundAllowNet).toEqual(installed)
  })

  it('invalidates by identity alone when commit confirmation is lost', async () => {
    const { repository, manager, transaction, cache } = fixture()
    transaction.mockImplementationOnce(async (fn) => {
      await fn(manager)
      throw new Error('connection lost after callback')
    })
    const apply = jest.fn().mockResolvedValue(undefined)
    await expect(
      repository.replaceOutbound('box1', 'org1', { mode: 'disabled', allow_net: [] }, apply),
    ).rejects.toThrow('uncertain')
    expect(apply).toHaveBeenCalledTimes(1)
    expect(cache.invalidateAndWait).toHaveBeenCalledTimes(1)
    expect(cache.invalidateAndWait.mock.calls[0][0]).toEqual({ id: 'box1', organizationId: 'org1', name: 'box1' })
  })

  it('rejects omission before dispatch and persists an explicit clear', async () => {
    const { repository, box } = fixture()
    Object.assign(box, { outboundDenyNet: ['example.org:443'] })
    const apply = jest.fn()
    await expect(repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [] }, apply)).rejects.toThrow(
      'deny_net',
    )
    expect(apply).not.toHaveBeenCalled()
    await expect(
      repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [], deny_net: [] }, apply),
    ).resolves.toMatchObject({ outboundDenyNet: null })
    expect(apply).toHaveBeenCalledTimes(1)
  })

  it('clears the first denial on the runner when persistence fails', async () => {
    const { repository, execute } = fixture()
    execute.mockRejectedValueOnce(new Error('write failed'))
    const apply = jest.fn()
    await expect(
      repository.replaceOutbound(
        'box1',
        'org1',
        { mode: 'enabled', allow_net: [], deny_net: ['example.org:443'] },
        apply,
      ),
    ).rejects.toThrow('write failed')
    expect(apply).toHaveBeenCalledTimes(2)
    expect(apply.mock.calls[1][1]).toEqual({ mode: 'enabled', allow_net: ['old.example'], deny_net: [] })
  })

  it.each([false, true])('only replays a port grant with an explicit denial marker (marked=%s)', async (marked) => {
    const { repository, box, execute } = fixture()
    box.outboundAllowNet = ['api.example.com:8443']
    if (marked) Object.assign(box, { outboundDenyNet: [] })
    execute.mockRejectedValueOnce(new Error('write failed'))
    const apply = jest.fn()
    const policy = { mode: 'enabled' as const, allow_net: [], deny_net: ['example.org:443'] }
    await expect(repository.replaceOutbound('box1', 'org1', policy, apply)).rejects.toThrow(
      marked ? 'write failed' : 'uncertain',
    )
    expect(apply).toHaveBeenCalledTimes(marked ? 2 : 1)
    expect(apply.mock.calls[0][1]).toEqual(policy)
    if (marked) {
      expect(apply.mock.calls[1][1]).toEqual({ mode: 'enabled', allow_net: ['api.example.com:8443'], deny_net: [] })
    }
  })

  it('applies before persistence and clears an old list', async () => {
    const { repository, manager, setValues, builder } = fixture()
    const apply = jest.fn().mockResolvedValue(undefined)
    const result = await repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [] }, apply)
    expect(manager.findOne).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({
        where: { id: 'box1', organizationId: 'org1' },
        lock: { mode: 'pessimistic_write' },
      }),
    )
    expect(apply.mock.invocationCallOrder[0]).toBeLessThan(builder.set.mock.invocationCallOrder[0])
    expect(setValues[0]).toEqual({
      outboundEnabled: true,
      outboundAllowNet: null,
      outboundDenyNet: null,
      updatedAt: expect.any(Function),
    })
    expect(result.outboundAllowNet).toBeNull()
    expect(result.updatedAt).toEqual(new Date('2026-12-09T00:00:00Z'))
  })

  it('does not persist when runtime application fails', async () => {
    const { repository, setValues } = fixture()
    const apply = jest.fn().mockRejectedValue(new Error('runner refused'))
    await expect(
      repository.replaceOutbound('box1', 'org1', { mode: 'disabled', allow_net: [] }, apply),
    ).rejects.toThrow('runner refused')
    expect(setValues).toHaveLength(0)
  })

  it('restores the previous policy when persistence fails', async () => {
    const { repository, execute } = fixture()
    execute.mockRejectedValue(new Error('database failed'))
    const apply = jest.fn().mockResolvedValue(undefined)
    await expect(
      repository.replaceOutbound('box1', 'org1', { mode: 'disabled', allow_net: [] }, apply),
    ).rejects.toThrow('database failed')
    expect(apply).toHaveBeenLastCalledWith(expect.anything(), { mode: 'enabled', allow_net: ['old.example'] })
  })

  it('persists a non-empty list and restores a default previous policy', async () => {
    const { repository, box, setValues, execute } = fixture()
    box.outboundEnabled = false
    box.outboundAllowNet = null as any
    execute.mockRejectedValueOnce(new Error('database failed'))
    const apply = jest.fn().mockResolvedValue(undefined)
    const policy = { mode: 'enabled' as const, allow_net: ['*.example.com'] }
    await expect(repository.replaceOutbound('box1', 'org1', policy, apply)).rejects.toThrow('database failed')
    expect(setValues[0]).toEqual({
      outboundEnabled: true,
      outboundAllowNet: ['*.example.com'],
      outboundDenyNet: null,
      updatedAt: expect.any(Function),
    })
    expect(apply).toHaveBeenLastCalledWith(expect.anything(), { mode: 'disabled', allow_net: [] })
  })

  it('reports an uncertain live policy when rollback also fails', async () => {
    const { repository, execute } = fixture()
    execute.mockRejectedValue(new Error('database failed'))
    const apply = jest.fn().mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('runner gone'))
    await expect(repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [] }, apply)).rejects.toThrow(
      'live policy is uncertain',
    )
  })

  it('reports a missing box', async () => {
    const { repository, manager } = fixture()
    manager.findOne.mockResolvedValue(null)
    await expect(
      repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [] }, jest.fn()),
    ).rejects.toThrow('Box not found')
  })

  it.each([
    ['stopping', { desiredState: BoxDesiredState.STOPPED }],
    ['unassigned', { runnerId: null }],
  ])('refuses a %s box before contacting the runner', async (_name, patch) => {
    const { repository, box } = fixture()
    Object.assign(box, patch)
    const apply = jest.fn()
    await expect(repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [] }, apply)).rejects.toThrow(
      'running box',
    )
    expect(apply).not.toHaveBeenCalled()
  })

  it('refuses a stopped box before contacting the runner', async () => {
    const { repository, box } = fixture()
    box.state = BoxState.STOPPED
    const apply = jest.fn()
    await expect(repository.replaceOutbound('box1', 'org1', { mode: 'enabled', allow_net: [] }, apply)).rejects.toThrow(
      'running box',
    )
    expect(apply).not.toHaveBeenCalled()
  })
})
