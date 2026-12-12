/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

/** Matches both mounted API paths and the registered templates used for replay discovery. */
export function isAgentApiPath(path: string): boolean {
  return /^\/(?:api\/)?v1\/(?:[^/]+\/)?boxes\/[^/]+\/agents(?:\/|$)/i.test(path)
}
