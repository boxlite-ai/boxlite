/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { withoutRegistryProxy } from '../../image/utils/image-ref.util'

const FILESTORE_PREPARE_PREFIX =
  /FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume (\S+) on instance (\S+) for box (\S+):/

function withoutFilestoreMountTarget(errorReason: string): string {
  const match = errorReason.match(FILESTORE_PREPARE_PREFIX)
  if (match) {
    return `FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume ${match[1]} on instance ${match[2]} for box ${match[3]}`
  }
  if (errorReason.includes('FILESTORE_VOLUME_PREPARE_FAILED')) {
    return 'FILESTORE_VOLUME_PREPARE_FAILED: Filestore volume preparation failed'
  }
  return errorReason
}

/**
 * A runner's failure as the box records it. A runner's words can name the
 * registry proxy a private image was pulled through; the recorded reason names
 * the upstream image the tenant asked for instead, and never the proxy's
 * address. Filestore preparation errors likewise keep resolved NFS targets
 * out of the public reason while retaining their stable code and logical IDs.
 *
 * `runnerReported` says whose words these are: a runner's own failure report
 * travels shaped `{ recoverable, errorReason }`, and everything else — the
 * transport, store, or lookup error the control plane hit while reaching the
 * runner — is this API's failure, not the box's.
 */
export function sanitizeBoxError(error: any): {
  recoverable: boolean
  errorReason: string
  runnerReported: boolean
} {
  const { recoverable, errorReason, runnerReported } = parseBoxError(error)
  // JSON a runner did not write can carry anything as its reason.
  return {
    recoverable,
    errorReason:
      typeof errorReason === 'string' ? withoutFilestoreMountTarget(withoutRegistryProxy(errorReason)) : errorReason,
    runnerReported,
  }
}

function parseBoxError(error: any): { recoverable: boolean; errorReason: string; runnerReported: boolean } {
  if (typeof error === 'string') {
    try {
      const errObj = JSON.parse(error) as Record<string, unknown> | null
      // A runner's own report travels shaped `{ recoverable, errorReason }`.
      // Any other JSON the transport handed over — a gateway's
      // `{"error":"bad gateway"}` — is this control plane's words, not the
      // runner's, and keeps the raw body as its reason.
      if (
        errObj !== null &&
        typeof errObj === 'object' &&
        typeof errObj.recoverable === 'boolean' &&
        typeof errObj.errorReason === 'string'
      ) {
        return { recoverable: errObj.recoverable, errorReason: errObj.errorReason, runnerReported: true }
      }
    } catch {
      // Not JSON: the plain-error path below records the string as sent.
    }
    return { recoverable: false, errorReason: error, runnerReported: false }
  } else if (
    error !== null &&
    typeof error === 'object' &&
    typeof error.recoverable === 'boolean' &&
    typeof error.errorReason === 'string'
  ) {
    // The in-process shape is the same report without the JSON envelope, so
    // the marker fields must carry the same types before the words count as
    // the runner's — a half-written object keeps the plain path below.
    return { recoverable: error.recoverable, errorReason: error.errorReason, runnerReported: true }
  } else if (typeof error === 'object' && error !== null && error.message) {
    return parseBoxError(error.message)
  }

  return { recoverable: false, errorReason: String(error), runnerReported: false }
}
