/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { reportedOutage } from '../../exceptions/dependency-outage.exception'
import { STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { withoutRegistryProxy } from '../../image/utils/image-ref.util'

const FILESTORE_PREPARE_PREFIX =
  /FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume (\S+) on instance (\S+) for box (\S+):(?: (VOLUME_SUBPATH_NOT_FOUND|VOLUME_SUBPATH_INVALID):)?/

function withoutFilestoreMountTarget(errorReason: string): string {
  const match = errorReason.match(FILESTORE_PREPARE_PREFIX)
  if (match) {
    const reason = `FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume ${match[1]} on instance ${match[2]} for box ${match[3]}`
    return match[4] ? `${reason}: ${match[4]}` : reason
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
  const outage = error instanceof Error && reportedOutage(error)
  if (outage) {
    return {
      recoverable: false,
      errorReason:
        outage === 'database_error'
          ? 'The database is temporarily unavailable.'
          : 'A dependency is temporarily unavailable.',
      code: 'engine_unavailable',
      runnerReported: false,
    }
  }
  const { recoverable, errorReason, code, runnerReported } = parseBoxError(error)
  // JSON a runner did not write can carry anything as its reason.
  return {
    recoverable,
    errorReason:
      typeof errorReason === 'string' ? withoutFilestoreMountTarget(withoutRegistryProxy(errorReason)) : errorReason,
    code: error === STALE_JOB_ERROR_REASON ? 'engine_unavailable' : code,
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
  let report = error
  if (typeof error === 'string') {
    try {
      report = JSON.parse(error)
    } catch {
      // Plain text is a control-plane failure.
    }
  }
  // A JSON envelope and an in-process report must carry the same typed markers.
  if (
    typeof report === 'object' &&
    typeof report?.recoverable === 'boolean' &&
    typeof report.errorReason === 'string'
  ) {
    return {
      recoverable: report.recoverable,
      errorReason: report.errorReason,
      code: typeof report.code === 'string' ? report.code : undefined,
      runnerReported: true,
    }
  }
  // A code alone describes a plain failure. Only a typed recovery report
  // changes ownership of the failure for late CREATE_BOX completion.
  if (typeof report?.errorReason === 'string' && typeof report.code === 'string' && !('recoverable' in report)) {
    return { errorReason: report.errorReason, code: report.code, recoverable: false, runnerReported: false }
  }
  // Preserve unrecognized JSON verbatim, including gateway bodies with a message.
  if (typeof error === 'object' && error?.message) return parseBoxError(error.message)
  return { recoverable: false, errorReason: String(error), runnerReported: false }
}
