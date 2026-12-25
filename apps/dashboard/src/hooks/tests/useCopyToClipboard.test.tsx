// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { act, useEffect } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { toast } from 'sonner'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useCopyToClipboard } from '../useCopyToClipboard'

vi.mock('sonner', () => ({ toast: { error: vi.fn() } }))

describe('clipboard feedback', () => {
  const writeText = vi.fn<() => Promise<void>>()
  let root: Root
  let host: HTMLDivElement
  let copy: ReturnType<typeof useCopyToClipboard>[1]

  function Probe({ timeout = 1300 }) {
    const [text, write] = useCopyToClipboard({ timeout })
    useEffect(() => {
      copy = write
    }, [write])
    return <output>{text}</output>
  }

  beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
    vi.stubGlobal('navigator', { clipboard: { writeText: writeText.mockResolvedValue(undefined) } })
    vi.useFakeTimers()
    host = document.createElement('div')
    root = createRoot(host)
    act(() => root.render(<Probe />))
  })

  afterEach(() => {
    act(() => root.unmount())
    vi.clearAllMocks()
    vi.useRealTimers()
    vi.unstubAllGlobals()
  })

  async function copyName() {
    await act(async () => {
      expect(await copy('box-1')).toBe(true)
    })
    expect(host.textContent).toBe('box-1')
  }

  it('cancels the pending reset when the button unmounts', async () => {
    await copyName()
    expect(vi.getTimerCount()).toBe(1)
    act(() => root.render(null))
    expect(vi.getTimerCount()).toBe(0)
  })

  it('does not schedule a reset for a write that finishes after unmount', async () => {
    let finish!: () => void
    writeText.mockReturnValueOnce(new Promise<void>((resolve) => (finish = resolve)))
    const pending = copy('box-1')
    act(() => root.render(null))
    finish()
    await expect(pending).resolves.toBe(true)
    expect(vi.getTimerCount()).toBe(0)
  })

  it('returns failure without posting a notification after unmount', async () => {
    writeText.mockRejectedValueOnce(new Error('Clipboard denied'))
    const pending = copy('box-1')
    act(() => root.render(null))
    await expect(pending).resolves.toBe(false)
    expect(toast.error).not.toHaveBeenCalled()
  })

  it('gives a repeated copy of the same name a full interval', async () => {
    await copyName()
    act(() => vi.advanceTimersByTime(1000))
    await copyName()
    act(() => vi.advanceTimersByTime(1299))
    expect(host.textContent).toBe('box-1')
    act(() => vi.advanceTimersByTime(1))
    expect(host.textContent).toBe('')
  })

  it('keeps feedback until unmount when the timeout is zero', async () => {
    act(() => root.render(<Probe timeout={0} />))
    await copyName()
    expect(vi.getTimerCount()).toBe(0)
  })
})
