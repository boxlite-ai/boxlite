import { bearer } from './auth'

describe('App bearer credentials', () => {
  it('accepts one token after a case-insensitive scheme', () => {
    expect(bearer('  bEaReR\t  bxt_token  ')).toBe('bxt_token')
  })

  it.each([undefined, 'Bearer ', 'Basic token', 'Bearer first second'])('rejects %s', (header) => {
    expect(bearer(header)).toBeNull()
  })
})
