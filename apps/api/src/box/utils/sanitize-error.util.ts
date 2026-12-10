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
 */
export function sanitizeBoxError(error: any): BoxFailure {
  const { recoverable, errorReason, code } = parseBoxError(error)
  // JSON a runner did not write can carry anything as its reason.
  return {
    recoverable,
    errorReason:
      typeof errorReason === 'string' ? withoutFilestoreMountTarget(withoutRegistryProxy(errorReason)) : errorReason,
    code,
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

type BoxFailure = { recoverable: boolean; errorReason: string; code?: string }

function parseBoxError(error: any): BoxFailure {
  if (typeof error === 'string') {
    try {
      const errObj = JSON.parse(error) as { recoverable: boolean; errorReason: string; code?: unknown }
      return { recoverable: errObj.recoverable, errorReason: errObj.errorReason, code: reportedCode(errObj.code) }
    } catch {
      return { recoverable: false, errorReason: error }
    }
  } else if (typeof error === 'object' && error !== null && 'recoverable' in error && 'errorReason' in error) {
    return { recoverable: error.recoverable, errorReason: error.errorReason, code: reportedCode(error.code) }
  } else if (typeof error === 'object' && error.message) {
    return parseBoxError(error.message)
  }

  return { recoverable: false, errorReason: String(error) }
}

function reportedCode(code: unknown): string | undefined {
  return typeof code === 'string' ? code : undefined
}
