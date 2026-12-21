// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { EventType, IncrementalSource, record, type eventWithTime } from 'posthog-js/rrweb'
import { expect, it, vi } from 'vitest'
import { recordingOptions } from '../console-recording'

it('keeps reviewed labels and numeric values in actual recorder events while masking customer data', async () => {
  document.body.innerHTML = `
    <button data-replay-label="Create Box">Create Box</button>
    <input data-replay-field="CPU" inputmode="decimal" value="0.125">
    <input value="private-project">
    <input type="password" value="private-password">
    <a href="/private-account" title="private-title">private-label</a>
    <code>private-api-key</code>
    <div class="xterm">private-terminal</div>`
  const [cpu, name] = document.querySelectorAll('input')
  const [link] = document.links
  const events: eventWithTime[] = []
  // Observe the bundled recorder's output before PostHog compresses or batches it.
  const stop = record({ ...recordingOptions.session_recording, emit: (e: eventWithTime) => events.push(e) })
  try {
    const snapshot = events.find((e) => e.type === EventType.FullSnapshot)
    expect(JSON.stringify(snapshot)).toContain('"textContent":"Create Box"')
    expect(JSON.stringify(snapshot)).toContain('"value":"0.125"')
    cpu.value = '2.5'
    cpu.dispatchEvent(new Event('input', { bubbles: true }))
    name.value = 'private-edit'
    name.dispatchEvent(new Event('input', { bubbles: true }))
    link.title = 'private-tooltip'
    link.childNodes[0].textContent = 'private-change'
    await vi.waitFor(() => {
      const updates = events.filter((event) => event.type === EventType.IncrementalSnapshot)
      expect(updates).toContainEqual(
        expect.objectContaining({ data: expect.objectContaining({ source: IncrementalSource.Input, text: '2.5' }) }),
      )
      expect(updates).toContainEqual(
        expect.objectContaining({ data: expect.objectContaining({ source: IncrementalSource.Input, text: '*' }) }),
      )
      expect(JSON.stringify(updates)).toContain('"title":"*"')
      expect(updates).toContainEqual(
        expect.objectContaining({
          data: expect.objectContaining({
            source: IncrementalSource.Mutation,
            texts: expect.arrayContaining([expect.objectContaining({ value: expect.stringMatching(/^\*+$/) })]),
          }),
        }),
      )
    })
    expect(JSON.stringify(events)).not.toContain('private-')
  } finally {
    stop?.()
    document.body.replaceChildren()
  }
})
