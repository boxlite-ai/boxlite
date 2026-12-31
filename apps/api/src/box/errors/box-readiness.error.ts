/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, HttpStatus } from '@nestjs/common'
import { isExplainedPullFailure } from '../../image/utils/pull-failure.util'
import { STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { JobStatus } from '../enums/job-status.enum'

const RUNNER_VM_READINESS_TIMEOUT_RE = /timed out.*waiting for it to become ready/i
const CONTROL_PLANE_START_TIMEOUT_REASON = 'Timeout while starting box'

/** Matches a control-plane timeout reason recorded without a Runner failure report. */
export function isControlPlaneTimeout(errorReason?: string | null): boolean {
  if (!errorReason) return false
  return errorReason === STALE_JOB_ERROR_REASON || errorReason.startsWith(CONTROL_PLANE_START_TIMEOUT_REASON)
}

/** Matches a Runner-reported VM startup readiness timeout, excluding control-plane timeout reasons. */
export function isRunnerVmReadinessTimeout(errorReason?: string | null): boolean {
  if (!errorReason) return false
  return !isControlPlaneTimeout(errorReason) && RUNNER_VM_READINESS_TIMEOUT_RE.test(errorReason)
}

// The answer each recorded cause of a Box failure gets. A cause this control
// plane recorded itself (`internal`) is not re-read from the reason.
const STATUS_OF: Record<string, HttpStatus> = {
  engine_unavailable: HttpStatus.SERVICE_UNAVAILABLE,
  image_pull_failed: HttpStatus.UNPROCESSABLE_ENTITY,
  invalid_argument: HttpStatus.BAD_REQUEST,
  invalid_state: HttpStatus.CONFLICT,
  resource_exhausted: HttpStatus.TOO_MANY_REQUESTS,
  internal: HttpStatus.INTERNAL_SERVER_ERROR,
}

/** What a Box recorded when it failed, as the entity or its public representation holds it. */
export type BoxFailure = {
  errorReason?: string | null
  failureCode?: string | null
  recoverable?: boolean | null
}

/**
 * The cause of a failure recorded before causes were kept. Its reason and its
 * recoverable flag are the only evidence, and a failure neither explains is an
 * internal error, because nothing shows the caller could have prevented it.
 */
function unrecordedCodeOf(failure: BoxFailure): string {
  if (isExplainedPullFailure(failure.errorReason)) return 'image_pull_failed'
  if (isRunnerVmReadinessTimeout(failure.errorReason) || isControlPlaneTimeout(failure.errorReason)) {
    return 'engine_unavailable'
  }
  return failure.recoverable ? 'resource_exhausted' : 'internal'
}

/**
 * A request for a Box that failed. The cause recorded with the failure decides
 * the answer: a Box that ran out of its disk is a 429, one whose platform job
 * died is a 503, and one nothing classifies is an internal error. A deletion
 * that did not finish also names the status of its job.
 */
export class BoxReadinessError extends HttpException {
  constructor(failure: BoxFailure, boxId?: string, message = 'Box state transition failed', jobStatus?: JobStatus) {
    const recorded = failure.failureCode
    const code = recorded && Object.hasOwn(STATUS_OF, recorded) ? recorded : unrecordedCodeOf(failure)
    super(
      {
        message: `${message}: ${failure.errorReason || 'Unknown error'}`,
        code,
        boxId,
        ...(jobStatus ? { jobStatus } : {}),
        recoverable: failure.recoverable === true,
      },
      STATUS_OF[code],
    )
  }
}
