// @vitest-environment jsdom
/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { within } from '@testing-library/dom'
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { BoxliteError } from '@/api/errors'
import type { IBuffer, ILink, ILinkProvider } from '@xterm/xterm'
import { BoxTerminal } from './BoxTerminal'

const mocks = vi.hoisted(() => ({
  api: {
    startTerminalExec: vi.fn(),
    terminalAttachUrl: vi.fn(),
    killTerminalExec: vi.fn(),
  },
  fit: vi.fn(),
  focus: vi.fn(),
  write: vi.fn(),
  clear: vi.fn(),
  dispose: vi.fn(),
  bottom: vi.fn(),
  scrollLines: vi.fn(),
  scrollToLine: vi.fn(),
  modes: { mouseTrackingMode: 'none' },
  options: { fontSize: 13, disableStdin: false, fontFamily: '' },
  input: undefined as ((data: string) => void) | undefined,
  resized: undefined as (() => void) | undefined,
  buffer: undefined as IBuffer | undefined,
  osc: undefined as ((data: string) => boolean) | undefined,
  links: undefined as ILinkProvider | undefined,
}))

vi.mock('@/hooks/useApi', () => ({ useApi: () => mocks.api }))
vi.mock('@/hooks/useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: { id: 'org-1' } }),
}))
vi.mock('@xterm/xterm/css/xterm.css', () => ({}))
vi.mock('@xterm/addon-fit', () => ({
  FitAddon: class {
    fit() {
      mocks.fit()
    }
  },
}))
vi.mock('@xterm/xterm', () => ({
  Terminal: class {
    constructor(options: typeof mocks.options) {
      mocks.options = options
    }
    get options() {
      return mocks.options
    }
    cols = 80
    rows = 24
    modes = mocks.modes
    scrollLines = mocks.scrollLines
    scrollToLine = mocks.scrollToLine
    textarea = document.createElement('textarea')
    loadAddon() {}
    open(container: HTMLElement) {
      const screen = document.createElement('div')
      screen.dataset.testid = 'terminal-screen'
      screen.className = 'xterm-screen'
      screen.appendChild(this.textarea)
      container.appendChild(screen)
    }
    focus() {
      mocks.focus()
      this.textarea.focus()
    }
    blur() {
      this.textarea.blur()
    }
    input(data: string) {
      mocks.input?.(data)
    }
    write(data: unknown) {
      mocks.write(data)
    }
    clear() {
      mocks.clear()
    }
    scrollToBottom() {
      mocks.bottom()
    }
    dispose() {
      mocks.dispose()
    }
    parser = {
      registerOscHandler(id: number, handler: (data: string) => boolean) {
        if (id === 52) mocks.osc = handler
      },
    }
    registerLinkProvider(provider: ILinkProvider) {
      mocks.links = provider
    }
    get buffer() {
      return { active: mocks.buffer }
    }
    onResize(callback: () => void) {
      mocks.resized = callback
      return { dispose() {} }
    }
    onData(callback: (data: string) => void) {
      mocks.input = callback
      return { dispose() {} }
    }
  },
}))

/** A WebSocket whose events the test fires; `close()` is silent, as the browser's close event comes later. */
class FakeSocket {
  static instances: FakeSocket[] = []
  readyState = 0
  binaryType = ''
  onopen: (() => void) | null = null
  onmessage: ((event: { data: unknown }) => void) | null = null
  onclose: (() => void) | null = null
  onerror: (() => void) | null = null
  constructor(readonly url: string) {
    FakeSocket.instances.push(this)
  }
  send = vi.fn()
  close() {
    this.readyState = 3
  }
}

/** Lets the component's pending promises settle. */
async function settle() {
  await act(async () => {
    await Promise.resolve()
    await Promise.resolve()
  })
}

describe('BoxTerminal', () => {
  let container: HTMLDivElement
  let root: Root
  let resize: () => void
  let frames: Map<number, FrameRequestCallback>

  beforeAll(() => {
    ;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true
    Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', { configurable: true, value: vi.fn() })
  })

  beforeEach(() => {
    vi.clearAllMocks()
    mocks.buffer = undefined
    mocks.modes.mouseTrackingMode = 'none'
    vi.stubGlobal('WebSocket', Object.assign(FakeSocket, { OPEN: 1 }))
    Object.defineProperty(document, 'fonts', { configurable: true, value: { ready: Promise.resolve() } })
    frames = new Map()
    let nextFrame = 0
    vi.stubGlobal(
      'requestAnimationFrame',
      vi.fn((callback: FrameRequestCallback) => {
        frames.set(++nextFrame, callback)
        return nextFrame
      }),
    )
    vi.stubGlobal(
      'cancelAnimationFrame',
      vi.fn((id: number) => frames.delete(id)),
    )
    vi.stubGlobal(
      'ResizeObserver',
      class {
        constructor(callback: () => void) {
          resize = callback
        }
        observe() {}
        disconnect() {}
      },
    )
    vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(800)
    vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(400)
    FakeSocket.instances = []
    mocks.api.startTerminalExec.mockReset().mockResolvedValue('exec-1')
    mocks.api.terminalAttachUrl.mockReset().mockResolvedValue('ws://api.test/attach?ticket=t')
    mocks.api.killTerminalExec.mockReset().mockResolvedValue(undefined)
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
  })

  afterEach(() => {
    act(() => root.unmount())
    container.remove()
    vi.useRealTimers()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
    document.documentElement.style.removeProperty('--font-mono')
    document.body.style.overflow = ''
    document.documentElement.style.scrollbarGutter = ''
  })

  function render() {
    act(() => root.render(<BoxTerminal boxId="box-1" />))
  }

  function open() {
    const socket = FakeSocket.instances.at(-1)!
    socket.readyState = 1
    act(() => socket.onopen?.())
    return socket
  }

  function flushFrames() {
    const pending = [...frames.values()]
    frames.clear()
    act(() => pending.forEach((callback) => callback(0)))
  }

  function reconnect() {
    act(() => [...container.querySelectorAll('button')].find((button) => button.textContent === 'Reconnect')!.click())
  }

  describe('running a program in place of a shell', () => {
    beforeEach(async () => {
      Object.assign(mocks, { osc: undefined, links: undefined, line: '' })
      act(() => root.render(<BoxTerminal boxId="box-1" command="exec sh open" />))
      await settle()
    })

    it('runs the program, and offers to open it again once it ends', async () => {
      expect(mocks.api.startTerminalExec).toHaveBeenCalledWith('org-1', 'box-1', 'exec sh open')
      const socket = open()
      act(() => socket.onmessage?.({ data: JSON.stringify({ type: 'exit', exit_code: 0 }) }))
      const again = [...container.querySelectorAll('button')].find((button) => button.textContent === 'Open again')
      act(() => again?.click())
      await settle()
      expect(mocks.api.startTerminalExec).toHaveBeenCalledTimes(2)
      expect(mocks.api.startTerminalExec).toHaveBeenLastCalledWith('org-1', 'box-1', 'exec sh open')
    })

    it('copies what the program asks to, and never tells it what the clipboard holds', () => {
      const clipboard = { writeText: vi.fn().mockResolvedValue(undefined), readText: vi.fn() }
      vi.stubGlobal('navigator', Object.assign(Object.create(navigator), { clipboard }))
      expect(mocks.osc?.('c;aHR0cHM6Ly9leGFtcGxlLmNvbS/DqQ==')).toBe(true)
      expect(clipboard.writeText.mock.calls).toEqual([['https://example.com/é']])
      expect(mocks.osc?.('c;?')).toBe(true)
      expect(clipboard.writeText).toHaveBeenCalledTimes(1)
      expect(clipboard.readText).not.toHaveBeenCalled()
    })

    // The columns that a real terminal gives each character.
    const show = async (text: string) => {
      const { Terminal } = await vi.importActual<typeof import('@xterm/xterm')>('@xterm/xterm')
      const terminal = new Terminal({ cols: 80, rows: 5 })
      await new Promise<void>((written) => terminal.write(text, written))
      mocks.buffer = terminal.buffer.active
    }

    it.each([
      ['wide characters', '中'.repeat(12) + ' https://example.com now', 26, 44],
      ['combining characters', 'e\u0301'.repeat(12) + ' https://example.com now', 14, 32],
      ['nothing, up to the edge', ' '.repeat(61) + 'https://example.com', 62, 80],
    ])('finds an address after %s', async (_, text, start, end) => {
      await show(text)
      const found = vi.fn()
      mocks.links?.provideLinks(1, found)
      expect(found.mock.calls[0][0]).toMatchObject([
        { text: 'https://example.com', range: { start: { x: start, y: 1 }, end: { x: end, y: 1 } } },
      ])
    })

    it('opens an address in a new tab that cannot reach this page', async () => {
      const openTab = vi.spyOn(window, 'open').mockReturnValue(null)
      await show('\r\n\r\nGo to https://example.com/a?b=c now')
      let links: ILink[] | undefined
      mocks.links?.provideLinks(3, (found) => (links = found))
      expect(links).toMatchObject([
        { text: 'https://example.com/a?b=c', range: { start: { x: 7, y: 3 }, end: { x: 31, y: 3 } } },
      ])
      links?.[0].activate({} as MouseEvent, links[0].text)
      expect(openTab).toHaveBeenCalledWith('https://example.com/a?b=c', '_blank', 'noopener,noreferrer')
    })
  })

  it('leaves the clipboard to the person in a shell', async () => {
    Object.assign(mocks, { osc: undefined, links: undefined })
    render()
    await settle()
    expect([mocks.osc, mocks.links]).toEqual([undefined, undefined])
  })

  it('loads the configured font without replacing the active shell', async () => {
    let loaded!: (faces: FontFace[]) => void
    const load = vi.fn().mockReturnValue(
      new Promise<FontFace[]>((resolve) => {
        loaded = resolve
      }),
    )
    Object.defineProperty(document, 'fonts', { configurable: true, value: { ready: Promise.resolve(), load } })
    document.documentElement.style.setProperty('--font-mono', '"Commit Mono", monospace')
    render()
    await settle()
    open()
    flushFrames()
    mocks.fit.mockClear()
    expect(load).toHaveBeenCalledWith('13px "Commit Mono", monospace')
    expect(mocks.options.fontFamily).toBe('ui-monospace, monospace')
    loaded([{} as FontFace])
    await settle()
    flushFrames()
    expect(mocks.options.fontFamily).toBe('"Commit Mono", monospace')
    expect(mocks.fit).toHaveBeenCalledTimes(1)
    expect(mocks.api.startTerminalExec).toHaveBeenCalledTimes(1)
    expect(mocks.api.killTerminalExec).not.toHaveBeenCalled()
  })

  it('keeps the active shell and fallback when font delivery fails', async () => {
    const load = vi.fn().mockRejectedValue(new Error('Font unavailable'))
    Object.defineProperty(document, 'fonts', { configurable: true, value: { ready: Promise.resolve(), load } })
    document.documentElement.style.setProperty('--font-mono', '"Commit Mono", monospace')
    render()
    await settle()
    expect(load).toHaveBeenCalledTimes(1)
    expect(mocks.options.fontFamily).toBe('ui-monospace, monospace')
    expect(FakeSocket.instances).toHaveLength(1)
    expect(mocks.api.killTerminalExec).not.toHaveBeenCalled()
  })

  it('ignores a font load that completes after unmount', async () => {
    let loaded!: (faces: FontFace[]) => void
    const load = vi.fn().mockReturnValue(
      new Promise<FontFace[]>((resolve) => {
        loaded = resolve
      }),
    )
    Object.defineProperty(document, 'fonts', { configurable: true, value: { ready: Promise.resolve(), load } })
    document.documentElement.style.setProperty('--font-mono', '"Commit Mono", monospace')
    render()
    await settle()
    act(() => root.unmount())
    const fits = mocks.fit.mock.calls.length
    loaded([{} as FontFace])
    await settle()
    flushFrames()
    expect(mocks.options.fontFamily).toBe('ui-monospace, monospace')
    expect(mocks.fit).toHaveBeenCalledTimes(fits)
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
  })

  // The old socket's close event lands after the new attempt has started, so
  // it must not mark that attempt as failed.
  it('keeps a reconnect connecting when the old socket closes late', async () => {
    render()
    await settle()
    const first = FakeSocket.instances[0]
    act(() => first.onmessage?.({ data: JSON.stringify({ type: 'exit', exit_code: 0 }) }))
    expect(container.textContent).toMatch(/session ended/i)

    reconnect()
    act(() => first.onclose?.())

    expect(container.textContent).not.toContain('could not connect')
    expect(container.textContent).toMatch(/connecting/i)
  })

  // A shell nobody can reach again would otherwise sit in the box until the
  // runner's idle reaper, once per mount, refresh and reconnect.
  it('ends the shell when the terminal unmounts', async () => {
    render()
    await settle()

    act(() => root.unmount())

    expect(mocks.api.killTerminalExec).toHaveBeenCalledWith('org-1', 'box-1', 'exec-1')
  })

  it('ends a shell that finishes starting after the terminal is gone', async () => {
    let started: (execId: string) => void = () => {}
    mocks.api.startTerminalExec.mockReturnValue(new Promise<string>((resolve) => (started = resolve)))
    render()

    act(() => root.unmount())
    started('exec-2')
    await settle()

    expect(mocks.api.terminalAttachUrl).not.toHaveBeenCalled()
    expect(mocks.api.killTerminalExec).toHaveBeenCalledWith('org-1', 'box-1', 'exec-2')
  })

  it('reports a lost connection separately from a shell exit', async () => {
    render()
    await settle()
    act(() => open().onclose?.())
    expect(container.textContent).toContain('Connection lost')
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
  })

  it.each(['exec', 'upgrade'])('shows the server balance message on %s refusal', async (phase) => {
    const error = BoxliteError.fromString('Server balance reason', { statusCode: 403, code: 'insufficient_balance' })
    if (phase === 'exec') mocks.api.startTerminalExec.mockRejectedValue(error)
    render()
    await settle()
    if (phase === 'upgrade') {
      mocks.api.terminalAttachUrl.mockRejectedValue(error)
      act(() => FakeSocket.instances[0].onerror?.())
      await settle()
    }
    expect(container.textContent).toContain('Server balance reason')
  })

  it('explains an open session closed for insufficient balance', async () => {
    render()
    await settle()
    const socket = open()
    mocks.api.terminalAttachUrl.mockRejectedValue(
      BoxliteError.fromString('Server balance reason', { statusCode: 403, code: 'insufficient_balance' }),
    )
    act(() => socket.onclose?.())
    await settle()
    expect(container.textContent).toContain('Server balance reason')
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
  })

  it('keeps a reconnected terminal connected when the timed-out attempt is refused late', async () => {
    vi.useFakeTimers()
    let refuse!: (error: Error) => void
    mocks.api.startTerminalExec.mockReturnValueOnce(
      new Promise<string>((_resolve, reject) => {
        refuse = reject
      }),
    )
    render()
    await settle()
    act(() => vi.advanceTimersByTime(30_000))
    expect(container.textContent).toContain('Connection timed out')

    reconnect()
    await settle()
    open()
    refuse(BoxliteError.fromString('Server balance reason', { statusCode: 403, code: 'insufficient_balance' }))
    await settle()

    expect(container.textContent).toContain('Connected')
    expect(container.textContent).not.toContain('Server balance reason')
  })

  it('releases the shell when attach-ticket acquisition fails', async () => {
    mocks.api.terminalAttachUrl.mockRejectedValue(new Error('ticket refused'))
    render()
    await settle()
    expect(mocks.api.killTerminalExec).toHaveBeenCalledWith('org-1', 'box-1', 'exec-1')
  })

  it('ignores old socket opens and output after reconnect', async () => {
    render()
    await settle()
    const old = open()
    act(() => old.onmessage?.({ data: JSON.stringify({ type: 'exit', exit_code: 0 }) }))
    reconnect()
    await settle()
    act(() => {
      old.onopen?.()
      old.onmessage?.({ data: new Uint8Array([1, 65]).buffer })
    })
    expect(container.textContent).toMatch(/connecting/i)
    expect(mocks.write).not.toHaveBeenCalled()
  })

  it('times out a pending start at 30 seconds and releases its late shell', async () => {
    vi.useFakeTimers()
    let started!: (id: string) => void
    mocks.api.startTerminalExec.mockReturnValue(
      new Promise<string>((resolve) => {
        started = resolve
      }),
    )
    render()
    act(() => vi.advanceTimersByTime(29_999))
    expect(container.textContent).toMatch(/connecting/i)
    act(() => vi.advanceTimersByTime(1))
    expect(container.textContent).toContain('Connection timed out')
    started('late-exec')
    await settle()
    expect(mocks.api.terminalAttachUrl).not.toHaveBeenCalled()
    expect(mocks.api.killTerminalExec).toHaveBeenCalledWith('org-1', 'box-1', 'late-exec')
  })

  it('releases a timed-out ticket attempt once without attaching late', async () => {
    vi.useFakeTimers()
    let ticket!: (url: string) => void
    mocks.api.terminalAttachUrl.mockReturnValue(
      new Promise<string>((resolve) => {
        ticket = resolve
      }),
    )
    render()
    await settle()
    act(() => vi.advanceTimersByTime(30_000))
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
    ticket('ws://api.test/late')
    await settle()
    expect(FakeSocket.instances).toHaveLength(0)
    act(() => root.unmount())
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
  })

  it('coalesces resize notifications into one animation frame', async () => {
    render()
    await settle()
    flushFrames()
    mocks.fit.mockClear()
    act(() => {
      resize()
      resize()
      resize()
    })
    expect(mocks.fit).not.toHaveBeenCalled()
    flushFrames()
    expect(mocks.fit).toHaveBeenCalledTimes(1)
  })

  it('skips hidden terminal geometry and cancels pending resize on unmount', async () => {
    render()
    await settle()
    flushFrames()
    mocks.fit.mockClear()
    vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(0)
    act(() => resize())
    flushFrames()
    expect(mocks.fit).not.toHaveBeenCalled()
    act(() => resize())
    act(() => root.unmount())
    expect(frames.size).toBe(0)
  })

  it('treats closing before open as a failed connection', async () => {
    render()
    await settle()
    const socket = FakeSocket.instances[0]
    socket.readyState = 3
    act(() => socket.onclose?.())
    expect(container.textContent).toContain('Could not connect')
  })

  it('refits when browser fonts become ready without reconnecting', async () => {
    let ready!: () => void
    Object.defineProperty(document, 'fonts', {
      configurable: true,
      value: {
        ready: new Promise<void>((resolve) => {
          ready = resolve
        }),
      },
    })
    render()
    await settle()
    flushFrames()
    mocks.fit.mockClear()
    ready()
    await settle()
    flushFrames()
    expect(mocks.fit).toHaveBeenCalledTimes(1)
    expect(mocks.api.startTerminalExec).toHaveBeenCalledTimes(1)
  })

  it('keeps explicit exit final during a reentrant close and disables further input', async () => {
    render()
    await settle()
    const socket = open()
    vi.spyOn(socket, 'close').mockImplementation(() => {
      socket.readyState = 3
      socket.onclose?.()
    })
    act(() => socket.onmessage?.({ data: JSON.stringify({ type: 'exit', exit_code: 0 }) }))
    expect(container.textContent).toContain('Session ended')
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
    expect(mocks.options.disableStdin).toBe(true)
    socket.send.mockClear()
    act(() => mocks.input?.('ignored'))
    expect(socket.send).not.toHaveBeenCalled()
  })

  it.each(['protocol', 'socket'])('ends a failed %s attach and exposes reconnect', async (kind) => {
    render()
    await settle()
    const socket = open()
    act(() =>
      kind === 'protocol'
        ? socket.onmessage?.({ data: JSON.stringify({ type: 'error', message: 'attach refused' }) })
        : socket.onerror?.(),
    )
    expect(container.textContent).toContain('Could not connect')
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
    if (kind === 'protocol') expect(mocks.write).toHaveBeenCalledWith('\r\nattach refused\r\n')
  })

  it('times out a WebSocket handshake but leaves an open session running', async () => {
    vi.useFakeTimers()
    render()
    await settle()
    act(() => vi.advanceTimersByTime(30_000))
    expect(container.textContent).toContain('Connection timed out')
    expect(FakeSocket.instances[0].readyState).toBe(3)
    reconnect()
    await settle()
    open()
    const released = mocks.api.killTerminalExec.mock.calls.length
    act(() => vi.advanceTimersByTime(60_000))
    expect(container.textContent).toContain('Connected')
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(released)
  })

  it('preserves binary input, output and deduplicated JSON resize frames', async () => {
    render()
    await settle()
    const socket = open()
    flushFrames()
    act(() => {
      resize()
      mocks.resized?.()
    })
    flushFrames()
    expect(socket.send).toHaveBeenCalledTimes(1)
    expect(JSON.parse(socket.send.mock.calls[0][0])).toEqual({ type: 'resize', cols: 80, rows: 24 })
    act(() => mocks.input?.('ls\r'))
    expect(socket.send).toHaveBeenLastCalledWith(new TextEncoder().encode('ls\r'))
    act(() => socket.onmessage?.({ data: new Uint8Array([1, 65, 66]).buffer }))
    expect(mocks.write).toHaveBeenCalledWith(new Uint8Array([65, 66]))
  })

  // New UI contracts: these controls had no equivalent in the base component.
  it('changes text size, clears and scrolls without replacing the shell', async () => {
    render()
    await settle()
    const socket = open()
    const sizes = container.querySelector<HTMLElement>('[aria-label="Terminal text size"]')
    expect(sizes).not.toBeNull()
    for (const size of ['12', '16']) {
      await act(async () => sizes?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })))
      const choices = [...document.querySelectorAll<HTMLElement>('[role="option"]')]
      expect(choices.map((option) => option.textContent)).toEqual(['12 px', '13 px', '14 px', '16 px'])
      await act(async () => choices.find((option) => option.textContent === `${size} px`)?.click())
      expect(mocks.options.fontSize).toBe(Number(size))
    }
    act(() => container.querySelector<HTMLButtonElement>('[aria-label="Clear terminal"]')!.click())
    act(() => container.querySelector<HTMLButtonElement>('[aria-label="Scroll to bottom"]')!.click())
    expect(mocks.clear).toHaveBeenCalledTimes(1)
    expect(mocks.bottom).toHaveBeenCalledTimes(1)
    expect(mocks.api.startTerminalExec).toHaveBeenCalledTimes(1)
    act(() => socket.onclose?.())
    reconnect()
    await settle()
    expect(mocks.options.fontSize).toBe(16)
  })
  it('maximizes and restores without replacing the terminal, buffer or shell', async () => {
    render()
    await settle()
    const socket = open()
    flushFrames()
    const region = container.querySelector('[aria-label="Box terminal"]')
    const screen = container.querySelector('[data-testid="terminal-screen"]')
    const background = document.createElement('button')
    const alreadyInert = document.createElement('div')
    alreadyInert.setAttribute('inert', '')
    container.append(background, alreadyInert)
    document.body.style.overflow = 'auto'
    document.documentElement.style.scrollbarGutter = 'stable'
    mocks.focus.mockClear()
    await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Maximize terminal"]')?.click())
    expect(mocks.focus).toHaveBeenCalledTimes(1)
    expect(region?.getAttribute('data-maximized')).toBe('true')
    expect(background.hasAttribute('inert')).toBe(true)
    expect(document.body.style.overflow).toBe('hidden')
    act(() => {
      resize()
      mocks.input?.('echo preserved\r')
    })
    flushFrames()
    expect(socket.send).toHaveBeenLastCalledWith(new TextEncoder().encode('echo preserved\r'))
    mocks.focus.mockClear()
    await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Restore terminal"]')?.click())
    expect(mocks.focus).toHaveBeenCalledTimes(1)
    expect(region?.hasAttribute('data-maximized')).toBe(false)
    expect(container.querySelector('[aria-label="Box terminal"]')).toBe(region)
    expect(container.querySelector('[data-testid="terminal-screen"]')).toBe(screen)
    expect(background.hasAttribute('inert')).toBe(false)
    expect(alreadyInert.hasAttribute('inert')).toBe(true)
    expect(document.body.style.overflow).toBe('auto')
    expect(document.documentElement.style.scrollbarGutter).toBe('stable')
    expect(mocks.api.startTerminalExec).toHaveBeenCalledTimes(1)
    expect(mocks.api.killTerminalExec).not.toHaveBeenCalled()
    expect(mocks.clear).not.toHaveBeenCalled()
    expect(mocks.dispose).not.toHaveBeenCalled()
  })

  describe('touch scrollback', () => {
    let screen: HTMLElement
    function touch(type: string, y: number, x = 10, fingers = 1) {
      const touches = Array.from({ length: fingers }, () => ({ clientX: x, clientY: y }))
      const event = Object.assign(new Event(type, { bubbles: true, cancelable: true }), { touches })
      screen.dispatchEvent(event)
      return event.defaultPrevented
    }

    beforeEach(async () => {
      mocks.scrollLines.mockReset()
      mocks.buffer = { type: 'normal', baseY: 40, viewportY: 20 } as IBuffer
      render()
      await settle()
      open()
      screen = within(container).getByTestId('terminal-screen')
      Object.defineProperty(screen, 'clientHeight', { configurable: true, value: 18 * 24 })
    })

    it('accumulates small moves in both directions and releases interrupted drags', () => {
      const buffer = { type: 'normal', baseY: 40, viewportY: 20 }
      mocks.buffer = buffer as IBuffer
      mocks.scrollLines.mockImplementation((rows: number) => {
        buffer.viewportY += rows
      })
      expect(touch('touchstart', 100)).toBe(false)
      expect(touch('touchmove', 110)).toBe(true)
      expect(mocks.scrollLines).not.toHaveBeenCalled()
      touch('touchmove', 120)
      touch('touchmove', 137)
      touch('touchmove', 100)
      expect(mocks.scrollLines.mock.calls).toEqual([[-1], [-1], [2]])
      expect(mocks.scrollToLine).not.toHaveBeenCalled()

      expect(touch('touchstart', 110, 10, 2)).toBe(false)
      expect(touch('touchmove', 150)).toBe(false)
      touch('touchstart', 100)
      touch('touchcancel', 100, 10, 0)
      expect(touch('touchmove', 150)).toBe(false)
      expect(mocks.scrollLines).toHaveBeenCalledTimes(3)
    })

    it('leaves other gestures to the browser and mouse-aware programs alone', () => {
      const viewport = Object.assign(new EventTarget(), { scale: 1 })
      vi.stubGlobal('visualViewport', viewport)
      touch('touchstart', 100)
      expect(touch('touchmove', 110, 80)).toBe(false)
      expect(touch('touchmove', 160)).toBe(false)
      touch('touchstart', 100)
      viewport.scale = 1.5
      expect(touch('touchmove', 160)).toBe(false)
      viewport.scale = 1
      mocks.modes.mouseTrackingMode = 'drag'
      touch('touchstart', 100)
      expect(touch('touchmove', 160)).toBe(false)
      mocks.modes.mouseTrackingMode = 'none'
      for (const [viewportY, y] of [
        [0, 150],
        [40, 50],
      ] as const) {
        mocks.buffer = { type: 'normal', baseY: 40, viewportY } as IBuffer
        touch('touchstart', 100)
        expect(touch('touchmove', y)).toBe(false)
      }
      expect(mocks.scrollLines).not.toHaveBeenCalled()
      // A stale viewport offset after a resize can move xterm to the wrong row.
      touch('touchstart', 100)
      expect(touch('touchmove', 150)).toBe(true)
      expect(mocks.scrollLines).toHaveBeenCalledWith(-2)
      expect(mocks.scrollToLine).toHaveBeenCalledWith(38)
      Object.defineProperty(screen, 'clientHeight', { value: 0 })
      touch('touchstart', 100)
      expect(touch('touchmove', 150)).toBe(false)
    })
  })

  it('releases an early touch focus so the first connected tap can open the keyboard', async () => {
    vi.stubGlobal('matchMedia', (query: string) => ({ matches: query === '(pointer: coarse)' }))
    render()
    await settle()
    const field = within(container).getByRole('textbox')
    field.focus()
    expect(document.activeElement).toBe(field)
    open()
    expect(document.activeElement).not.toBe(field)
    const focused = vi.fn()
    field.addEventListener('focus', focused)
    field.focus()
    expect(focused).toHaveBeenCalledOnce()
  })

  it('sends each editing-only Backspace and Return once, leaving handled keys and composition to xterm', async () => {
    render()
    await settle()
    const field = within(container).getByRole('textbox')
    const edit = (type: string, inputType: string, init: InputEventInit = {}) =>
      field.dispatchEvent(new InputEvent(type, { inputType, ...init }))
    expect(edit('beforeinput', 'insertLineBreak', { cancelable: true })).toBe(true)
    const socket = open()
    flushFrames()
    socket.send.mockClear()

    expect(edit('beforeinput', 'deleteContentBackward', { cancelable: true })).toBe(false)
    edit('beforeinput', 'insertLineBreak')
    edit('input', 'insertLineBreak')
    edit('input', 'insertParagraph')
    edit('input', 'deleteContentBackward')
    edit('input', 'deleteContentBackward', { isComposing: true })
    edit('input', 'insertText', { data: 'a' })
    const enter = new KeyboardEvent('keydown', { key: 'Enter', cancelable: true })
    enter.preventDefault()
    field.dispatchEvent(enter)
    edit('input', 'insertLineBreak')
    field.dispatchEvent(new KeyboardEvent('keyup', { key: 'Enter' }))
    field.dispatchEvent(new KeyboardEvent('keydown', { keyCode: 229 }))
    edit('input', 'deleteContentBackward')
    field.dispatchEvent(new FocusEvent('blur'))
    edit('input', 'deleteContentBackward')
    expect(socket.send.mock.calls.map(([bytes]) => [...bytes])).toEqual([[127], [13], [13], [127], [127]])
  })

  it('keeps the typing session expanded through pinch zoom until the keyboard is dismissed', async () => {
    const viewport = Object.assign(new EventTarget(), { height: window.innerHeight, offsetTop: 0, scale: 1 })
    vi.stubGlobal('visualViewport', viewport)
    vi.stubGlobal('matchMedia', (query: string) => ({ matches: query === '(pointer: coarse)' }))
    render()
    await settle()
    open()
    const region = within(container).getByRole('region', { name: 'Box terminal' })
    const field = within(region).getByRole('textbox')
    const button = (name: string) => within(region).getByRole('button', { name })
    const resizeViewport = (height: number, scale: number) =>
      act(() => {
        Object.assign(viewport, { height, scale })
        viewport.dispatchEvent(new Event('resize'))
      })

    expect(document.activeElement).not.toBe(field)
    const press = new MouseEvent('mousedown', { bubbles: true, cancelable: true })
    button('Show keyboard').dispatchEvent(press)
    expect(press.defaultPrevented).toBe(false)
    act(() => button('Show keyboard').click())
    expect(document.activeElement).toBe(field)
    expect(region.hasAttribute('data-maximized')).toBe(false)
    resizeViewport(340, 1)
    expect(region.style.height).toBe('340px')
    resizeViewport(170, 2)
    expect(region.hasAttribute('data-maximized')).toBe(true)
    expect(region.style.height).toBe('')
    resizeViewport(340, 1)
    expect(region.style.height).toBe('340px')
    resizeViewport(170, 2)
    button('Hide keyboard').dispatchEvent(press)
    expect(press.defaultPrevented).toBe(true)
    act(() => button('Hide keyboard').click())
    expect(document.activeElement).not.toBe(field)
    expect(region.hasAttribute('data-maximized')).toBe(false)

    act(() => button('Show keyboard').click())
    expect(region.hasAttribute('data-maximized')).toBe(false)
    resizeViewport(window.innerHeight, 1)
    act(() => button('Maximize terminal').click())
    act(() => {
      button('Restore terminal').dispatchEvent(new MouseEvent('click', { bubbles: true, detail: 1 }))
    })
    expect(document.activeElement).not.toBe(field)
    expect(region.hasAttribute('data-maximized')).toBe(false)
    expect(FakeSocket.instances).toHaveLength(1)
  })

  it('fits the maximized shell above the mobile keyboard and releases the viewport on restore', async () => {
    const viewport = Object.assign(new EventTarget(), { height: 370, offsetTop: 0, scale: 1 })
    vi.stubGlobal('visualViewport', viewport)
    vi.stubGlobal('matchMedia', (query: string) => ({ matches: query === '(pointer: coarse)' }))
    render()
    await settle()
    open()
    const region = container.querySelector<HTMLElement>('[aria-label="Box terminal"]')
    if (!region) throw new Error('Missing terminal region')
    const screen = region.querySelector('[data-testid="terminal-screen"]')
    await act(async () => region.querySelector<HTMLButtonElement>('[aria-label="Maximize terminal"]')?.click())
    expect(region.style.height).toBe('370px')
    expect(region.querySelector('[role="status"]')?.textContent).toBe('Connected')
    viewport.offsetTop = 24
    viewport.dispatchEvent(new Event('scroll'))
    expect(region.style.top).toBe('24px')
    viewport.scale = 2
    viewport.dispatchEvent(new Event('resize'))
    expect(region.style.height).toBe('')
    expect(region.style.top).toBe('')
    viewport.scale = 1
    viewport.height = 210
    viewport.dispatchEvent(new Event('resize'))
    expect(region.style.height).toBe('210px')
    await act(async () => region.querySelector<HTMLButtonElement>('[aria-label="Restore terminal"]')?.click())
    viewport.dispatchEvent(new Event('resize'))
    viewport.dispatchEvent(new Event('scroll'))
    expect(region.style.height).toBe('')
    expect(region.style.top).toBe('')
    expect(region.querySelector('[data-testid="terminal-screen"]')).toBe(screen)
    expect(FakeSocket.instances).toHaveLength(1)
    expect(mocks.api.startTerminalExec).toHaveBeenCalledTimes(1)
  })

  it('returns keyboard focus from maximized xterm to Restore without consuming Escape or Tab', async () => {
    render()
    await settle()
    open()
    await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Maximize terminal"]')?.click())
    const screen = container.querySelector<HTMLElement>('[data-testid="terminal-screen"]')!
    const textarea = within(screen).getByRole('textbox')
    const terminalKey = vi.fn()
    textarea.addEventListener('keydown', terminalKey)
    const shortcut = new KeyboardEvent('keydown', {
      key: 'F6',
      ctrlKey: true,
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    })
    await act(async () => {
      textarea.dispatchEvent(shortcut)
    })
    const restore = container.querySelector<HTMLButtonElement>('[aria-label="Restore terminal"]')!
    expect(document.activeElement).toBe(restore)
    expect(shortcut.defaultPrevented).toBe(true)
    expect(terminalKey).not.toHaveBeenCalled()
    textarea.focus()
    for (const key of ['Escape', 'Tab', 'F6']) {
      const event = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true })
      textarea.dispatchEvent(event)
      expect(event.defaultPrevented).toBe(false)
    }
    expect(terminalKey).toHaveBeenCalledTimes(3)
    await act(async () => restore.click())
    expect(container.querySelector('[aria-label="Box terminal"]')?.hasAttribute('data-maximized')).toBe(false)
  })

  it('restores covered controls and page scrolling when maximized Terminal unmounts', async () => {
    render()
    await settle()
    const background = document.createElement('button')
    container.append(background)
    await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Maximize terminal"]')?.click())
    expect(background.hasAttribute('inert')).toBe(true)
    await act(async () => root.unmount())
    expect(background.hasAttribute('inert')).toBe(false)
    expect(document.body.style.overflow).toBe('')
    expect(mocks.api.killTerminalExec).toHaveBeenCalledTimes(1)
  })
})
