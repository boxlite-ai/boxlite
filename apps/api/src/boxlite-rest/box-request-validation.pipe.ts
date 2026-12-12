/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { BadRequestException, type ValidationError } from '@nestjs/common'
import { ReplayValidationPipe } from '../common/replay-validation.pipe'

export class BoxRequestValidationPipe extends ReplayValidationPipe {
  override createExceptionFactory() {
    return (errors: ValidationError[] = []) =>
      new BadRequestException({ message: this.flattenValidationErrors(errors), code: 'invalid_argument' })
  }
}
