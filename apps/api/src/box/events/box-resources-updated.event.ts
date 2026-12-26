/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Box } from '../entities/box.entity'

export class BoxResourcesUpdatedEvent {
  constructor(
    public readonly box: Box,
    public readonly effectiveAt?: Date,
  ) {}
}
