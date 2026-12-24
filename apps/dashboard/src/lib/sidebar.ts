/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { getLocalStorageItem, setLocalStorageItem } from './local-storage'

const key = 'boxlite-navigation-expanded'

export function readSidebarExpanded() {
  return getLocalStorageItem(key) !== 'false'
}

export function saveSidebarExpanded(expanded: boolean) {
  setLocalStorageItem(key, String(expanded))
}
