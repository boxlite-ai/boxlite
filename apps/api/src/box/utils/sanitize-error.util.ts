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
export function sanitizeBoxError(error: any): BoxFailure {
  const { recoverable, errorReason, code, runnerReported } = parseBoxError(error)
  // JSON a runner did not write can carry anything as its reason.
  return {
    recoverable,
    errorReason:
      typeof errorReason === 'string' ? withoutFilestoreMountTarget(withoutRegistryProxy(errorReason)) : errorReason,
    code,
    runnerReported,
  }
}

/**
 * The code a failed lifecycle step is recorded under. A runner that sent one
 * is believed. What only this service knows comes next: a failed image pull,
 * then a disk the customer can recover. Anything else stays unknown.
 */
export function failureCodeOf(
  failure: { code?: string; recoverable: boolean },
  imagePullFailed = false,
): string | undefined {
  return (
    failure.code ?? (imagePullFailed ? 'image_pull_failed' : failure.recoverable ? 'resource_exhausted' : undefined)
  )
}

type BoxFailure = { recoverable: boolean; errorReason: string; code?: string; runnerReported: boolean }

function parseBoxError(error: any): BoxFailure {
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
        return {
          recoverable: errObj.recoverable,
          errorReason: errObj.errorReason,
          code: reportedCode(errObj.code),
          runnerReported: true,
        }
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
    return {
      recoverable: error.recoverable,
      errorReason: error.errorReason,
      code: reportedCode(error.code),
      runnerReported: true,
    }
  } else if (typeof error === 'object' && error !== null && error.message) {
    return parseBoxError(error.message)
  }

  return { recoverable: false, errorReason: String(error), runnerReported: false }
}

function reportedCode(code: unknown): string | undefined {
  return typeof code === 'string' ? code : undefined
}
