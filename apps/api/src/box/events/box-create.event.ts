/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Box } from '../entities/box.entity'
import type { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import type { BoxStateRequest } from './box-state-updated.event'

export class BoxCreatedEvent {
  constructor(
    public readonly box: Box,
    public readonly committedState?: { checkpointState: BoxCheckpointState | null },
    public readonly request?: BoxStateRequest,
  ) {}
}
