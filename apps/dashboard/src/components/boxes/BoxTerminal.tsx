/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { isInsufficientBalance } from '@/api/errors'
import { StatusIndicator } from '@/components/ResourceLayout'
import { Button } from '@/components/ui/button'
import { ArrowDownToLine, Eraser, Keyboard, Maximize2, Minimize2, RefreshCw } from '@/components/ui/icon'
import { Kbd } from '@/components/ui/kbd'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { useApi } from '@/hooks/useApi'
import { useSelectedOrganization } from '@/hooks/useSelectedOrganization'
import { cn } from '@/lib/utils'
import { FitAddon } from '@xterm/addon-fit'
import { Terminal } from '@xterm/xterm'
import '@xterm/xterm/css/xterm.css'
import { useEffect, useRef, useState } from 'react'
import { decodeAttachFrame } from './attachFrame'

type Status = 'connecting' | 'open' | 'exited' | 'failed' | 'lost' | 'timed-out' | 'insufficient-balance'

// The insufficient-balance line is the server's message.
const STATUS_LINE: Record<Exclude<Status, 'insufficient-balance'>, string> = {
  connecting: 'Connecting…',
  open: 'Connected',
  exited: 'Session ended',
  failed: 'Could not connect',
  lost: 'Connection lost',
  'timed-out': 'Connection timed out',
}
const FONT_SIZES = [12, 13, 14, 16]

function hasCoarsePointer() {
  return window.matchMedia?.('(pointer: coarse)').matches
}

// xterm 6.0 uses a virtual viewport without touch scrolling (xtermjs/xterm.js#5489).
function bindTouchScrollback(container: HTMLElement, terminal: Terminal) {
  const screen = container.querySelector<HTMLElement>('.xterm-screen')
  if (!screen) return
  const controller = new AbortController()
  const { signal } = controller
  let drag: { x: number; y: number; rowHeight: number; claimed: boolean } | undefined
  const reset = () => {
    drag = undefined
  }
  const canScroll = (event: TouchEvent) =>
    event.touches.length === 1 &&
    (window.visualViewport?.scale ?? 1) === 1 &&
    terminal.buffer.active.type === 'normal' &&
    terminal.buffer.active.baseY > 0 &&
    terminal.modes.mouseTrackingMode === 'none'

  const start = (event: TouchEvent) => {
    if (!canScroll(event)) return reset()
    const { clientX, clientY } = event.touches[0]
    const rowHeight = screen.clientHeight / terminal.rows
    if (rowHeight <= 0) return reset()
    drag = { x: clientX, y: clientY, rowHeight, claimed: false }
  }
  const move = (event: TouchEvent) => {
    if (!drag) return
    if (!canScroll(event) || !event.cancelable || event.defaultPrevented) return reset()
    const { clientX, clientY } = event.touches[0]
    const delta = drag.y - clientY
    if (!drag.claimed) {
      // Let the page take sideways drags and gestures starting against a history boundary.
      if (Math.abs(delta) <= Math.abs(clientX - drag.x)) return reset()
      const { viewportY, baseY } = terminal.buffer.active
      if (delta < 0 ? viewportY === 0 : viewportY === baseY) return reset()
      drag.claimed = true
    }
    // Cancel the first move before the page starts panning, even for part of a row.
    event.preventDefault()
    const rows = Math.trunc(delta / drag.rowHeight)
    if (rows) {
      // After a zoom or resize xterm 6 can still scroll from the old pixel offset.
      // Anchor the move to the first visible row and correct any jump synchronously.
      const buffer = terminal.buffer.active
      const target = Math.max(0, Math.min(buffer.baseY, buffer.viewportY + rows))
      terminal.scrollLines(rows)
      if (buffer.viewportY !== target) terminal.scrollToLine(target)
      drag.y -= rows * drag.rowHeight
    }
  }
  screen.addEventListener('touchstart', start, { passive: true, signal })
  screen.addEventListener('touchmove', move, { passive: false, signal })
  screen.addEventListener('touchend', reset, { signal })
  screen.addEventListener('touchcancel', reset, { signal })
  return () => controller.abort()
}

// Some on-screen keyboards send edits without key events. Keep them on xterm's normal input path.
function bindTerminalEdits(terminal: Terminal) {
  const field = terminal.textarea
  if (!field) return
  const controller = new AbortController()
  const { signal } = controller
  let handledByXterm = false
  const reset = () => {
    handledByXterm = false
  }
  field.addEventListener(
    'keydown',
    (event) => {
      // xterm cancels handled keys and compares the textarea asynchronously for IME key code 229.
      handledByXterm = event.defaultPrevented || event.keyCode === 229
    },
    { capture: true, signal },
  )
  field.addEventListener('keyup', reset, { signal })
  field.addEventListener('blur', reset, { signal })

  const edit = (event: Event) => {
    if (!(event instanceof InputEvent) || event.isComposing || event.defaultPrevented) return
    if (terminal.options.disableStdin || handledByXterm) return
    if (event.type === 'beforeinput' && !event.cancelable) return
    const { inputType } = event
    if (inputType !== 'deleteContentBackward' && inputType !== 'insertLineBreak' && inputType !== 'insertParagraph')
      return
    // Canceling beforeinput suppresses the matching input. Otherwise input is the fallback.
    event.preventDefault()
    terminal.input(inputType === 'deleteContentBackward' ? '\x7f' : '\r')
  }
  field.addEventListener('beforeinput', edit, { signal })
  field.addEventListener('input', edit, { signal })
  return () => controller.abort()
}

// xterm resolves colors when assigned, so a change to the root theme class needs a fresh palette.
function followTerminalTheme(terminal: Terminal) {
  const root = document.documentElement
  const update = () => {
    const styles = getComputedStyle(root)
    const color = (token: string) => `hsl(${styles.getPropertyValue(token)})`
    terminal.options.theme = {
      background: color('--background'),
      foreground: color('--foreground'),
      cursor: color('--primary'),
      cursorAccent: color('--background'),
      selectionBackground: color('--primary'),
      red: color('--destructive-foreground'),
      green: color('--success-foreground'),
      yellow: color('--warning-foreground'),
      blue: color('--info-foreground'),
      cyan: color('--primary'),
      brightBlack: color('--muted-foreground'),
    }
  }
  update()
  const observer = new MutationObserver(update)
  observer.observe(root, { attributes: true, attributeFilter: ['class'] })
  return observer
}

function statusColor(status: Status) {
  switch (status) {
    case 'connecting':
      return 'hsl(var(--warning))'
    case 'open':
      return 'hsl(var(--success))'
    case 'exited':
      return 'hsl(var(--muted-foreground))'
    default:
      return 'hsl(var(--destructive))'
  }
}

// A phone keyboard can shrink and pan the visible area without resizing the page.
function followVisibleViewport(region: HTMLElement) {
  const viewport = window.visualViewport
  if (!viewport) return
  const sync = () => {
    const fit = viewport.scale === 1 && viewport.height > 0
    region.style.top = fit ? `${viewport.offsetTop}px` : ''
    region.style.height = fit ? `${viewport.height}px` : ''
  }
  sync()
  viewport.addEventListener('resize', sync)
  viewport.addEventListener('scroll', sync)
  return () => {
    viewport.removeEventListener('resize', sync)
    viewport.removeEventListener('scroll', sync)
    region.style.top = ''
    region.style.height = ''
  }
}

/** Lets a program put text on the clipboard. It still cannot read what is there. */
function copyForProgram(terminal: Terminal) {
  terminal.parser.registerOscHandler(52, (data) => {
    try {
      const bytes = Uint8Array.from(atob(data.slice(data.indexOf(';') + 1)), (char) => char.charCodeAt(0))
      void navigator.clipboard.writeText(new TextDecoder().decode(bytes)).catch(() => {})
    } catch {
      // A request to read the clipboard is no Base64 and gets no answer.
    }
    return true
  })
}

/** Makes an address clickable when it fits on one line. */
function openLinks(terminal: Terminal) {
  terminal.registerLinkProvider({
    provideLinks(y, found) {
      const line = terminal.buffer.active.getLine(y - 1)
      if (!line) return found(undefined)
      // The column of each character: a wide one fills two cells, and one cell can hold several.
      const columns: number[] = []
      for (let x = 0; x < line.length; x++) {
        const cell = line.getCell(x)
        if (cell?.getWidth()) columns.push(...Array(cell.getChars().length || 1).fill(x + 1))
      }
      columns.push(line.length + 1)
      found(
        [...line.translateToString(true).matchAll(/https?:\/\/[^\s"'<>]+/g)].map(({ 0: text, index }) => ({
          text,
          range: { start: { x: columns[index], y }, end: { x: columns[index + text.length] - 1, y } },
          activate: () => void window.open(text, '_blank', 'noopener,noreferrer'),
        })),
      )
    },
  })
}

/**
 * An interactive shell in the box: a TTY execution over the `/v1` attach
 * WebSocket (stdin as binary frames; stdout as `[channel][bytes]`; resize as
 * a JSON text frame). Unmounting ends the shell; closing the page leaves it
 * to the runner, which ends it once it has had no client for 5 minutes.
 * Connecting again starts a fresh shell. `command` runs in place of the shell.
 */
export function BoxTerminal({
  boxId,
  boxName,
  className,
  command,
}: {
  boxId: string
  boxName?: string
  className?: string
  command?: string
}) {
  const api = useApi()
  const { selectedOrganization } = useSelectedOrganization()
  const organizationId = selectedOrganization?.id
  const regionRef = useRef<HTMLDivElement>(null)
  const [maximized, setMaximized] = useState(false)
  const [keyboardOpen, setKeyboardOpen] = useState(false)
  const expanded = maximized || keyboardOpen
  const viewportButtonRef = useRef<HTMLButtonElement>(null)
  const containerRef = useRef<HTMLDivElement>(null)
  const terminalRef = useRef<Terminal | null>(null)
  const refitRef = useRef<(() => void) | null>(null)
  const fontSizeRef = useRef(13)
  const [status, setStatus] = useState<Status>('connecting')
  const [balanceMessage, setBalanceMessage] = useState('')
  const [attempt, setAttempt] = useState(0)

  useEffect(() => {
    const container = containerRef.current
    if (!container || !organizationId) return
    let disposed = false
    let stopped = false
    let opened = false
    let socket: WebSocket | undefined
    let execId: string | undefined
    const endShell = (id: string) => void api.killTerminalExec(organizationId, boxId, id).catch(() => {})
    const releaseShell = () => {
      if (!execId) return
      const id = execId
      execId = undefined
      endShell(id)
    }
    const terminal = new Terminal({
      cursorBlink: true,
      disableStdin: true,
      fontSize: fontSizeRef.current,
      fontFamily: 'ui-monospace, monospace',
      lineHeight: 1.2,
      minimumContrastRatio: 4.5,
    })
    const themeObserver = followTerminalTheme(terminal)
    terminalRef.current = terminal
    const fit = new FitAddon()
    terminal.loadAddon(fit)
    terminal.open(container)
    const unbindEdits = bindTerminalEdits(terminal)
    const unbindScrollback = bindTouchScrollback(container, terminal)
    // iOS can shrink and pan the visual viewport without resizing the layout viewport.
    const viewport = window.visualViewport
    setKeyboardOpen(false)
    const syncKeyboard = () => {
      const focused = !terminal.options.disableStdin && document.activeElement === terminal.textarea
      // During pinch zoom the viewport height cannot tell us whether the keyboard changed.
      if (!focused || !viewport) setKeyboardOpen(false)
      else if (viewport.scale === 1) setKeyboardOpen(viewport.height < window.innerHeight - 1)
    }
    viewport?.addEventListener('resize', syncKeyboard)
    terminal.textarea?.addEventListener('focus', syncKeyboard)
    terminal.textarea?.addEventListener('blur', syncKeyboard)
    if (command) {
      copyForProgram(terminal)
      openLinks(terminal)
    }
    setStatus('connecting')

    let sentSize = ''
    const sendResize = () => {
      const size = `${terminal.cols}:${terminal.rows}`
      if (
        !stopped &&
        socket?.readyState === WebSocket.OPEN &&
        container.clientWidth > 0 &&
        container.clientHeight > 0 &&
        size !== sentSize
      ) {
        socket.send(JSON.stringify({ type: 'resize', cols: terminal.cols, rows: terminal.rows }))
        sentSize = size
      }
    }
    let resizeFrame: number | undefined
    // Measure after layout settles, once per frame; hidden tabs must not resize the guest to minimum geometry.
    const scheduleFit = () => {
      if (disposed || resizeFrame !== undefined) return
      resizeFrame = requestAnimationFrame(() => {
        resizeFrame = undefined
        if (disposed || container.clientWidth === 0 || container.clientHeight === 0) return
        fit.fit()
        sendResize()
      })
    }
    refitRef.current = scheduleFit
    scheduleFit()
    void document.fonts?.ready.then(scheduleFit)
    const fontFamily = getComputedStyle(document.documentElement).getPropertyValue('--font-mono').trim()
    if (fontFamily) {
      void document.fonts
        ?.load?.(`${fontSizeRef.current}px ${fontFamily}`)
        .then((faces) => {
          if (disposed || faces.length === 0) return
          terminal.options.fontFamily = fontFamily
          scheduleFit()
        })
        .catch(() => {
          // Keep the usable monospace fallback and active shell if the font is unavailable.
        })
    }
    const resizeObserver = new ResizeObserver(scheduleFit)
    resizeObserver.observe(container)
    const onResize = terminal.onResize(sendResize)
    const encoder = new TextEncoder()
    const onData = terminal.onData((data) => {
      if (!stopped && socket?.readyState === WebSocket.OPEN) socket.send(encoder.encode(data))
    })
    const finish = (next: Exclude<Status, 'connecting' | 'open'>) => {
      if (stopped) return
      // Mark stopped first: close events and pending API results may arrive during cleanup.
      stopped = true
      clearTimeout(connectionTimer)
      terminal.options.disableStdin = true
      setKeyboardOpen(false)
      setStatus(next)
      socket?.close()
      releaseShell()
    }
    const connectionTimer = setTimeout(() => finish('timed-out'), 30_000)
    const showBalance = (error: Error) => {
      setBalanceMessage(error.message)
      setStatus('insufficient-balance')
    }

    void (async () => {
      try {
        execId = await api.startTerminalExec(organizationId, boxId, command)
        // A late start still owns a shell, even after timeout or unmount.
        if (stopped) return releaseShell()
        const url = await api.terminalAttachUrl(organizationId, boxId, execId)
        if (stopped) return
        socket = new WebSocket(url)
        socket.binaryType = 'arraybuffer'
        socket.onopen = () => {
          if (stopped) return
          opened = true
          clearTimeout(connectionTimer)
          // A tap during setup can leave the read-only field focused. The next tap needs a new focus event.
          const touch = hasCoarsePointer()
          if (touch && document.activeElement === terminal.textarea) terminal.blur()
          terminal.options.disableStdin = false
          setStatus('open')
          scheduleFit()
          // A phone keyboard needs a user gesture. Leave the input ready for the first tap.
          if (!touch) terminal.focus()
        }
        socket.onmessage = (event) => {
          if (stopped) return
          const frame = decodeAttachFrame(event.data)
          if (frame.kind === 'output') terminal.write(frame.bytes)
          else if (frame.kind === 'exit') finish('exited')
          else if (frame.kind === 'error') {
            terminal.write(`\r\n${frame.message}\r\n`)
            finish('failed')
          }
        }
        // A socket closed by cleanup reports late, after the next attempt
        // has started; its close is not that attempt's failure.
        const ended = (next: 'failed' | 'lost') => {
          if (stopped || !execId) return
          // Browser WebSockets hide why a handshake failed or an open session closed.
          // A fresh ticket reports the current admission reason.
          const hint = api.terminalAttachUrl(organizationId, boxId, execId)
          finish(next)
          void hint.catch((error) => {
            if (!disposed && isInsufficientBalance(error)) showBalance(error)
          })
        }
        socket.onclose = () => ended(opened ? 'lost' : 'failed')
        socket.onerror = () => ended('failed')
      } catch (error) {
        // A replaced attempt must not overwrite the status of the one after it.
        if (disposed) return
        if (isInsufficientBalance(error)) {
          finish('insufficient-balance')
          showBalance(error)
        } else finish('failed')
      }
    })()

    return () => {
      disposed = true
      stopped = true
      clearTimeout(connectionTimer)
      socket?.close()
      releaseShell()
      if (resizeFrame !== undefined) cancelAnimationFrame(resizeFrame)
      resizeObserver.disconnect()
      unbindEdits?.()
      unbindScrollback?.()
      viewport?.removeEventListener('resize', syncKeyboard)
      terminal.textarea?.removeEventListener('focus', syncKeyboard)
      terminal.textarea?.removeEventListener('blur', syncKeyboard)
      themeObserver.disconnect()
      onResize.dispose()
      onData.dispose()
      terminal.dispose()
      terminalRef.current = null
      refitRef.current = null
    }
  }, [api, boxId, organizationId, command, attempt])

  // Keep xterm in place: only its viewport changes. Covered app controls must not receive focus.
  useEffect(() => {
    refitRef.current?.()
    if (!expanded || !regionRef.current) return
    const background = new Map<HTMLElement, boolean>()
    let branch: HTMLElement | null = regionRef.current
    while (branch?.parentElement && branch !== document.body) {
      for (const sibling of Array.from(branch.parentElement.children)) {
        if (sibling !== branch && sibling instanceof HTMLElement) {
          background.set(sibling, sibling.hasAttribute('inert'))
          sibling.setAttribute('inert', '')
        }
      }
      branch = branch.parentElement
    }
    const previousOverflow = document.body.style.overflow
    const previousGutter = document.documentElement.style.scrollbarGutter
    document.body.style.overflow = 'hidden'
    document.documentElement.style.scrollbarGutter = 'auto'
    const releaseViewport = followVisibleViewport(regionRef.current)
    return () => {
      releaseViewport?.()
      for (const [element, wasInert] of background) {
        if (!wasInert) element.removeAttribute('inert')
      }
      document.body.style.overflow = previousOverflow
      document.documentElement.style.scrollbarGutter = previousGutter
    }
  }, [expanded])

  return (
    <div
      ref={regionRef}
      role="region"
      aria-label="Box terminal"
      onKeyDownCapture={(event) => {
        if (event.key !== 'F6' || !event.ctrlKey || !event.shiftKey || event.altKey || event.metaKey) return
        if (!(event.target instanceof Node) || !containerRef.current?.contains(event.target)) return
        event.preventDefault()
        event.stopPropagation()
        viewportButtonRef.current?.focus()
      }}
      data-maximized={expanded || undefined}
      className={cn(
        'flex min-h-0 min-w-0 flex-col overflow-clip bg-background tracking-normal',
        className,
        expanded && 'fixed inset-0 z-[55]',
      )}
    >
      <div className="order-last flex max-h-[70%] shrink-0 flex-wrap items-center gap-x-2 gap-y-1 overflow-y-auto px-2 pb-2 pt-1 font-sans text-meta text-foreground [container-type:inline-size] sm:px-4 sm:pb-3 [@media(max-height:480px)]:py-1">
        {maximized && !keyboardOpen && (
          <span className="max-w-[40vw] truncate font-mono font-semibold" title={boxName ?? boxId}>
            {boxName ?? boxId}
          </span>
        )}
        <div className="flex min-w-0 items-center gap-3">
          <StatusIndicator
            role="status"
            color={statusColor(status)}
            className={cn(
              'min-w-0 text-muted-foreground [&>span]:whitespace-normal [overflow-wrap:anywhere]',
              status === 'open' && '[@container(max-width:350px)]:[&>span:last-child]:sr-only',
            )}
            normalizeLabel={false}
            label={status === 'insufficient-balance' ? balanceMessage : STATUS_LINE[status]}
          />
          {status !== 'connecting' && status !== 'open' && (
            <Button
              variant="outline"
              size="sm"
              className="[@media(pointer:coarse)]:min-h-11"
              title={command ? undefined : 'Start a fresh shell session'}
              onClick={() => setAttempt((n) => n + 1)}
            >
              <RefreshCw className="size-4" />
              {command && status === 'exited' ? 'Open again' : 'Reconnect'}
            </Button>
          )}
        </div>
        {maximized && !keyboardOpen && (
          <span className="inline-flex items-center gap-1.5 text-muted-foreground">
            Toolbar
            <Kbd className="normal-case tracking-normal">Ctrl+Shift+F6</Kbd>
          </span>
        )}
        <div
          role="group"
          aria-label="Terminal controls"
          onMouseDown={(event) => {
            // Keep the keyboard from moving the controls between pointer down and click.
            if (keyboardOpen) event.preventDefault()
          }}
          className="ml-auto flex items-center gap-1 rounded-control border border-border bg-card p-0.5 [@media(pointer:coarse)]:gap-0 [@media(pointer:coarse)]:[&>button]:min-h-11 [@media(pointer:coarse)]:[&>button]:min-w-11"
        >
          {status === 'open' && (
            <Button
              variant="quiet"
              size="icon-sm"
              className="hidden text-primary [@media(pointer:coarse)]:inline-flex"
              aria-label={keyboardOpen ? 'Hide keyboard' : 'Show keyboard'}
              onClick={() => {
                const terminal = terminalRef.current
                terminal?.blur()
                if (!keyboardOpen) terminal?.focus()
              }}
            >
              <Keyboard className="size-4" />
            </Button>
          )}
          <Select
            defaultValue="13"
            onValueChange={(value) => {
              const size = Number(value)
              if (!FONT_SIZES.includes(size)) return
              fontSizeRef.current = size
              const terminal = terminalRef.current
              if (!terminal) return
              terminal.options.fontSize = size
              refitRef.current?.()
            }}
          >
            <SelectTrigger
              aria-label="Terminal text size"
              title="Terminal text size"
              size="xs"
              className="w-[4.5rem] gap-1 border-transparent px-2 text-meta tabular-nums shadow-none hover:bg-control-hover max-[359px]:w-11 max-[359px]:gap-0 max-[359px]:px-1 max-[359px]:[&_.unit]:hidden"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent
              align="end"
              className="z-[60] min-w-20"
              onCloseAutoFocus={(event) => {
                event.preventDefault()
                terminalRef.current?.focus()
              }}
            >
              {FONT_SIZES.map((size) => (
                <SelectItem key={size} value={String(size)} className="[@media(pointer:coarse)]:min-h-11">
                  {size}
                  <span className="unit"> px</span>
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <Button
            variant="quiet"
            size="icon-sm"
            aria-label="Clear terminal"
            title="Clear display and scrollback; keep the current line and shell"
            onClick={() => {
              terminalRef.current?.clear()
              terminalRef.current?.focus()
            }}
          >
            <Eraser className="size-4" />
          </Button>
          <Button
            variant="quiet"
            size="icon-sm"
            aria-label="Scroll to bottom"
            title="Scroll to bottom"
            onClick={() => {
              terminalRef.current?.scrollToBottom()
              terminalRef.current?.focus()
            }}
          >
            <ArrowDownToLine className="size-4" />
          </Button>
          <span aria-hidden="true" className="mx-1 h-4 w-px bg-border max-[359px]:hidden" />
          <Button
            variant="quiet"
            size="icon-sm"
            ref={viewportButtonRef}
            aria-keyshortcuts="Control+Shift+F6"
            aria-label={expanded ? 'Restore terminal' : 'Maximize terminal'}
            title={`${expanded ? 'Restore terminal' : 'Maximize terminal'} (Ctrl+Shift+F6 to focus)`}
            aria-pressed={expanded}
            onClick={(event) => {
              setMaximized(!expanded)
              // Tapping Restore must not reopen the keyboard. Enter and Space have detail 0.
              const touchRestore = expanded && event.detail > 0 && hasCoarsePointer()
              if (keyboardOpen || touchRestore) terminalRef.current?.blur()
              else terminalRef.current?.focus()
            }}
          >
            {expanded ? <Minimize2 className="size-4" /> : <Maximize2 className="size-4" />}
          </Button>
        </div>
      </div>
      <div className="relative min-h-0 flex-1">
        {/* FitAddon measures the host's full box, so keep the gutters outside it. */}
        <div
          ref={containerRef}
          className={cn(
            'absolute inset-2 [@media(pointer:coarse)]:[&_.xterm-helper-textarea]:[font-size:1rem]',
            'sm:inset-x-4 sm:top-4 [@media(max-height:480px)]:inset-y-1',
            // xterm halves the opacity of dim text. Keep program-selected colors intact.
            '[&_.xterm-rows_span.xterm-dim:not([class*=xterm-fg-],[class*=xterm-bg-],[style*=background-color])]:text-muted-foreground',
          )}
        />
      </div>
    </div>
  )
}
