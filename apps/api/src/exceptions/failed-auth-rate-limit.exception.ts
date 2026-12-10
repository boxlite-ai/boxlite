/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HttpException, HttpStatus } from '@nestjs/common'
import { throttlerMessage } from '@nestjs/throttler'

export class FailedAuthRateLimitError extends HttpException {
  constructor() {
    super({ message: throttlerMessage, code: 'resource_exhausted' }, HttpStatus.TOO_MANY_REQUESTS)
  }
}
