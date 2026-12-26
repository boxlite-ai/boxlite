/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */

export const deadlineElapsed = Symbol('analytics deadline elapsed')

/**
 * Waits for `work` until `deadlineAt` (epoch milliseconds). Work that misses the
 * deadline stays detached so a stalled Redis or SQL call cannot hold delivery,
 * and its later rejection is still observed by the race.
 */
export async function beforeDeadline<T>(work: Promise<T>, deadlineAt: number): Promise<T | typeof deadlineElapsed> {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    return await Promise.race([
      work,
      new Promise<typeof deadlineElapsed>((resolve) => {
        timer = setTimeout(() => resolve(deadlineElapsed), Math.max(0, deadlineAt - Date.now()))
      }),
    ])
  } finally {
    if (timer) clearTimeout(timer)
  }
}
