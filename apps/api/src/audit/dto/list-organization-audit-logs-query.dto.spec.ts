import { plainToInstance } from 'class-transformer'
import { validate } from 'class-validator'
import { ListOrganizationAuditLogsQueryDto } from './list-audit-logs-query.dto'

describe('ListOrganizationAuditLogsQueryDto', () => {
  const parse = (query: Record<string, string>) => plainToInstance(ListOrganizationAuditLogsQueryDto, query)

  it.each([
    ['true', true],
    ['false', false],
  ])('reads userVisible=%s as %s', async (raw, expected) => {
    const dto = parse({ userVisible: raw })
    expect(dto.userVisible).toBe(expected)
    expect(await validate(dto)).toEqual([])
  })

  it.each(['1', 'tru', 'yes'])('rejects userVisible=%s', async (raw) => {
    const errors = await validate(parse({ userVisible: raw }))
    expect(errors.map((error) => error.property)).toEqual(['userVisible'])
  })

  it('leaves the new filters unset when they are not given', async () => {
    const dto = parse({})
    expect(dto.userVisible).toBeUndefined()
    expect(dto.targetType).toBeUndefined()
    expect(dto.targetId).toBeUndefined()
    expect(await validate(dto)).toEqual([])
  })

  it('passes the target through as given', () => {
    const dto = parse({ targetType: 'box', targetId: 'wYNaPkRC4LwR' })
    expect(dto).toMatchObject({ targetType: 'box', targetId: 'wYNaPkRC4LwR' })
  })
})
