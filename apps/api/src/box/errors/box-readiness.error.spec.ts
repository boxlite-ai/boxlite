/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { STALE_JOB_ERROR_REASON } from '../constants/box.constants'
import { BoxReadinessError, isControlPlaneTimeout, isRunnerVmReadinessTimeout } from './box-readiness.error'

describe('isControlPlaneTimeout', () => {
  it.each([
    STALE_JOB_ERROR_REASON,
    'Timeout while starting box',
    'Timeout while starting box: Box is in unknown state on runner',
  ])('matches %p', (reason) => {
    expect(isControlPlaneTimeout(reason)).toBe(true)
  })

  it.each([
    null,
    undefined,
    '',
    'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)',
    'Failed to mount filestore volume',
  ])('rejects %p', (reason) => {
    expect(isControlPlaneTimeout(reason)).toBe(false)
  })
})

describe('isRunnerVmReadinessTimeout', () => {
  it('matches Runner VM readiness timeout messages', () => {
    expect(
      isRunnerVmReadinessTimeout(
        'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)',
      ),
    ).toBe(true)
    expect(isRunnerVmReadinessTimeout('Timed out waiting for it to become ready')).toBe(true)
  })

  it.each([
    null,
    undefined,
    '',
    STALE_JOB_ERROR_REASON,
    'Timeout while starting box',
    'Timeout while starting box: Box is in unknown state on runner',
    'Image pull failed: manifest unknown',
  ])('rejects %p', (reason) => {
    expect(isRunnerVmReadinessTimeout(reason)).toBe(false)
  })
})

describe('BoxReadinessError unrecorded timeout classification', () => {
  it.each([
    [
      'runner VM readiness timeout',
      'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)',
    ],
    ['control-plane start timeout', 'Timeout while starting box'],
    ['control-plane unknown start timeout', 'Timeout while starting box: Box is in unknown state on runner'],
    ['stale job timeout', STALE_JOB_ERROR_REASON],
  ])('classifies unrecorded %s as 503 engine_unavailable', (_label, errorReason) => {
    const err = new BoxReadinessError({ errorReason, failureCode: null, recoverable: false }, 'box-1')
    expect(err.getStatus()).toBe(503)
    expect(err.getResponse()).toMatchObject({ code: 'engine_unavailable', boxId: 'box-1', recoverable: false })
  })

  it('keeps unclassified unrecorded non-recoverable errors as 500 internal', () => {
    const err = new BoxReadinessError(
      { errorReason: 'unexpected crash', failureCode: null, recoverable: false },
      'box-1',
    )
    expect(err.getStatus()).toBe(500)
    expect(err.getResponse()).toMatchObject({ code: 'internal', boxId: 'box-1' })
  })

  it('respects an explicitly recorded internal failureCode over errorReason', () => {
    const err = new BoxReadinessError(
      {
        errorReason: 'The VM failed to start: timed out after 30s waiting for it to become ready. (code=12)',
        failureCode: 'internal',
        recoverable: false,
      },
      'box-1',
    )
    expect(err.getStatus()).toBe(500)
    expect(err.getResponse()).toMatchObject({ code: 'internal', boxId: 'box-1' })
  })
})
