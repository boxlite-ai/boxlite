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

  it('rejects a userVisible value other than true or false', async () => {
    const errors = await validate(parse({ userVisible: '1' }))
    expect(errors.map((error) => error.property)).toEqual(['userVisible'])
  })
})
