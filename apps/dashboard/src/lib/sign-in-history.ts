/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

// Only the history entry that launched hosted sign-in should intercept Back.
export function isSignInEntry(): boolean {
  return window.history.state?.boxliteSignIn === true
}

export function isSignInHistoryReturn(): boolean {
  if (!isSignInEntry()) return false
  const navigation = performance.getEntriesByType?.('navigation')[0] as PerformanceNavigationTiming | undefined
  return navigation?.type === 'back_forward'
}
