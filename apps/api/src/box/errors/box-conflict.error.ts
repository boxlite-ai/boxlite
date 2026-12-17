/*
 * Copyright Daytona Platforms Inc.
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException } from '@nestjs/common'

export class BoxConflictError extends ConflictException {
  constructor() {
    super({ message: 'Box was modified by another operation', code: 'invalid_state' })
  }
}

/** The conditional insert queued no job, so reconciliation can safely retry. */
export class BoxJobSnapshotConflictError extends BoxConflictError {}
