/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

/**
 * A deployment replaces the page files, so a tab that is still open can ask for one that is gone.
 *
 * Vite cannot load a file → the page needs it → the server has another build → reload once
 */
const failedLoads = new WeakSet<object>()

const TRIED_CHANGES = 'boxlite-tried-builds'

/** Vite announces a file it could not load, then throws the same error to whoever imported the file. */
export function rememberFailedLoads() {
  window.addEventListener('vite:preloadError', ({ payload }) => failedLoads.add(payload))
}

export function isFailedLoad(error: unknown) {
  return error instanceof Error && failedLoads.has(error)
}

/** The hash in the name of this script covers every file that it leads to, so it names the build. */
function buildOf(page: Document) {
  return page.querySelector('script[type="module"][src]')?.getAttribute('src')
}

/** Names the change from this tab's build to the one the server has now, if they differ. */
export async function findBuildChange() {
  try {
    const answer = await fetch('/', { cache: 'no-store', signal: AbortSignal.timeout(10_000) })
    if (!answer.ok) return undefined
    const running = buildOf(document)
    const served = buildOf(new DOMParser().parseFromString(await answer.text(), 'text/html'))
    return running && served && running !== served ? `${running}>${served}` : undefined
  } catch {
    return undefined
  }
}

/** False if this tab already reloaded for the change, or cannot remember that it did: it could loop. */
export function reloadOnce(change: string) {
  try {
    const tried: string[] = JSON.parse(sessionStorage.getItem(TRIED_CHANGES) ?? '[]')
    if (tried.includes(change)) return false
    sessionStorage.setItem(TRIED_CHANGES, JSON.stringify([...tried, change]))
  } catch {
    return false
  }
  window.location.reload()
  return true
}
