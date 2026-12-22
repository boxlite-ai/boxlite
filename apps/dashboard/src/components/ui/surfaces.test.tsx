// @vitest-environment jsdom
/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { renderToStaticMarkup } from 'react-dom/server'
import { assert, expect, it } from 'vitest'
import { Button } from './button'
import { Card } from './card'
import { Input } from './input'
import { InputGroup, InputGroupInput, InputGroupTextarea } from './input-group'
import { Textarea } from './textarea'

it('keeps the input group responsible for its corners and focus ring', () => {
  const container = document.createElement('div')
  container.innerHTML = renderToStaticMarkup(
    <Card>
      <Input />
      <Textarea />
      <InputGroup>
        <InputGroupInput />
      </InputGroup>
      <InputGroup>
        <InputGroupTextarea />
      </InputGroup>
    </Card>,
  )

  const card = container.firstElementChild
  assert.isNotNull(card)
  expect(card.classList).toContain('rounded-surface')
  for (const control of card.children) expect(control.classList).toContain('rounded-control')
  const groups = card.querySelectorAll('[role="group"]')
  expect(groups).toHaveLength(2)
  for (const group of groups) {
    expect(group.className).toContain(':focus-visible]:ring-2')
    const field = group.firstElementChild
    assert.isNotNull(field)
    expect(field.classList).toContain('rounded-none')
    expect(field.classList).not.toContain('rounded-control')
    expect(field.classList).toContain('focus-visible:ring-0')
  }
})

it('allows a compact button to join a square surface without losing its focus outline', () => {
  const container = document.createElement('div')
  container.innerHTML = renderToStaticMarkup(
    <>
      <Button>Save</Button>
      <Button size="sm" className="rounded-none">
        Copy
      </Button>
    </>,
  )
  const [standalone, button] = container.querySelectorAll('button')
  expect(standalone.classList).toContain('rounded-control')
  expect(button.classList).toContain('rounded-none')
  expect(button.classList).not.toContain('rounded-control')
  expect(button.classList).toContain('h-7')
  expect(button.classList).toContain('focus-visible:outline-ring')
})
