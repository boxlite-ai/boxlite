/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { copyEntity } from './entity-copy.util'

class Named {
  constructor(
    public name: string,
    public tags: string[],
  ) {}

  describe(): string {
    return `named:${this.name}`
  }
}

describe('copyEntity', () => {
  it('returns an independent shallow peer with the same fields', () => {
    const source = new Named('original', ['a'])
    source['extra'] = 'own-property'

    const copy = copyEntity(source)
    copy.name = 'mutated'
    copy.tags.push('b')

    expect(copy.name).toBe('mutated')
    expect(source.name).toBe('original')
    // structuredClone deep-copies, so array mutations do not bleed through.
    expect(source.tags).toEqual(['a'])
    expect(copy['extra']).toBe('own-property')
  })

  it('keeps the prototype so methods survive the copy', () => {
    const copy = copyEntity(new Named('kept', []))

    expect(copy).toBeInstanceOf(Named)
    expect(copy.describe()).toBe('named:kept')
  })

  it('copies plain objects too', () => {
    const source = { id: 'box-1', nested: { at: new Date('2026-01-01T00:00:00.000Z') } }

    const copy = copyEntity(source)
    copy.nested.at = new Date('2027-01-01T00:00:00.000Z')

    expect(copy.id).toBe('box-1')
    expect(source.nested.at).toEqual(new Date('2026-01-01T00:00:00.000Z'))
  })
})
