// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { describe, expect, it } from 'vitest'
import { replayMasking } from '../replay-masking'

const { maskTextFn, maskInputFn, maskAttributeFn, blockSelector } = replayMasking

function field(name: string) {
  const input = document.createElement('input')
  input.dataset.replayField = name
  input.inputMode = name === 'CPU' || name === 'Memory' ? 'decimal' : 'numeric'
  return input
}

describe('Console replay masks', () => {
  it('shows only the direct matching label and masks its marker and later text changes', () => {
    const button = document.createElement('button')
    const child = document.createElement('span')
    button.append(child)
    button.dataset.replayLabel = 'Create Box'
    expect(maskTextFn('Create Box', button)).toBe('Create Box')
    expect(maskTextFn('Create Box', child)).toMatch(/^\*+$/)
    expect(maskTextFn('Create Box for Alice', button)).toMatch(/^\*+$/)
    expect(maskTextFn('private')).toMatch(/^\*+$/)
    expect(maskAttributeFn('data-replay-label', 'Create Box', button)).toBe('*')
  })

  it.each(['ph-mask', 'ph-no-capture', 'ph-ignore-input', 'xterm'])('respects the %s ancestor', (className) => {
    const wrapper = document.createElement('div')
    wrapper.className = className
    const label = document.createElement('span')
    label.dataset.replayLabel = 'Boxes'
    const input = field('CPU')
    wrapper.append(label, input)
    expect(maskTextFn('Boxes', label)).toMatch(/^\*+$/)
    expect(maskInputFn('2', input)).toBe('*')
    expect(maskAttributeFn('value', '2', input)).toBe('*')
    expect(maskAttributeFn('class', 'private', label)).toBe('*')
  })

  it.each([
    ['CPU', '0.125'],
    ['CPU', '16'],
    ['CPU', '1.234'],
    ['Memory', '0.1259765625'],
    ['Memory', '32'],
    ['Disk', '10'],
    ['duration', '30'],
  ])('keeps the %s value %s through both masking passes', (name, value) => {
    const input = field(name)
    const masked = maskInputFn(value, input)
    expect(masked).toBe(value)
    expect(maskAttributeFn('value', masked, input)).toBe(value)
  })

  it.each([
    ['CPU', '0.124'],
    ['CPU', '16.001'],
    ['CPU', '4.0001'],
    ['CPU', '1e1'],
    ['CPU', '2.'],
    ['Memory', '0.1'],
    ['Memory', '3.01'],
    ['Disk', '0'],
    ['Disk', '3.5'],
    ['duration', '12345'],
    ['duration', '3 '],
    ['duration', 'key-3'],
    ['Disk', '001'],
    ['unknown', '1'],
  ])('masks invalid %s drafts such as %s', (name, value) => {
    const input = field(name)
    expect(maskInputFn(value, input)).toMatch(/^\*+$/)
    expect(maskAttributeFn('value', value, input)).toBe('*')
  })

  it('fails closed for missing context, unmarked fields, passwords and invalid controls', () => {
    expect(maskInputFn('1')).toBe('*')
    const unmarked = document.createElement('input')
    unmarked.inputMode = 'numeric'
    const input = field('CPU')
    input.setAttribute('aria-invalid', 'true')
    const password = field('CPU')
    password.type = 'password'
    const revealedPassword = field('CPU')
    revealedPassword.setAttribute('data-rr-is-password', 'true')
    const wrongMode = field('CPU')
    wrongMode.inputMode = 'text'
    const select = document.createElement('select')
    select.dataset.replayField = 'Disk'
    for (const element of [input, unmarked, password, revealedPassword, wrongMode, select]) {
      expect(maskInputFn('1', element)).toBe('*')
      expect(maskAttributeFn('value', '1', element)).toBe('*')
    }
  })

  it.each(['hidden', 'checkbox', 'radio', 'file', 'submit', 'image', 'reset', 'button'])(
    'blocks %s controls outside input masking',
    (type) => {
      const input = document.createElement('input')
      input.type = type
      expect(input.matches(blockSelector)).toBe(true)
    },
  )

  it('keeps layout while masking customer strings, styles and URLs', () => {
    const element = document.createElement('a')
    expect(maskAttributeFn('class', 'flex gap-2', element)).toBe('flex gap-2')
    expect(maskAttributeFn('rr_width', '40px', element)).toBe('40px')
    expect(maskAttributeFn('data-state', 'active', element)).toBe('active')
    expect(maskAttributeFn('_cssText', '.flex{display:flex}', document.createElement('style'))).toBe(
      '.flex{display:flex}',
    )
    for (const key of [
      'title',
      'href',
      'aria-label',
      'placeholder',
      'id',
      'src',
      'value',
      'style',
      'data-state',
      'data-account-id',
      '_cssText',
    ]) {
      expect(maskAttributeFn(key, 'https://example.test/private?secret=key', element)).toBe('*')
    }
  })

  it('keeps SVG icon geometry while excluding external references', () => {
    const icon = document.createElementNS('http://www.w3.org/2000/svg', 'path')
    expect(maskAttributeFn('d', 'M2 2h20v20Z', icon)).toBe('M2 2h20v20Z')
    expect(maskAttributeFn('stroke', 'currentColor', icon)).toBe('currentColor')
    expect(maskAttributeFn('fill', 'url(https://example.test/private)', icon)).toBe('*')
    expect(maskAttributeFn('d', 'secret', icon)).toBe('*')
  })
})
