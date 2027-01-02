/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { ActorKind } from '../../common/context/actor-kind.enum'
import type { Context } from '../../common/context/context'
import type { PlatformReason } from '../../common/context/platform-reason.enum'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'

export type BoxStateCause = {
  readonly actorKind?: ActorKind
  /** Correlates the drain stop request and its confirmed skip with one usage period. */
  readonly drainStopJobId?: string
  readonly reason?:
    | PlatformReason
    | 'create_timeout'
    | 'warm_pool_claim'
    | 'checkpoint_restored'
    | 'checkpoint_import_failed'
    | 'checkpoint_cancelled'
}

/** A delayed sync can pick up a newer request, even for the same desired state. */
export class BoxStateRequest {
  private readonly boxId: string
  private readonly updatedAt: Date
  private readonly cause: BoxStateCause

  constructor(box: Box, { actorKind, reason }: Context) {
    this.boxId = box.id
    this.updatedAt = box.updatedAt
    this.cause = { actorKind, reason }
  }

  causeFor(box: Box): BoxStateCause | undefined {
    if (this.boxId === box.id && this.updatedAt && this.updatedAt.getTime() === box.updatedAt?.getTime()) {
      return this.cause
    }
  }
}

export class BoxStateUpdatedEvent {
  constructor(
    public readonly box: Box,
    public readonly oldState: BoxState,
    public readonly newState: BoxState,
    public readonly cause?: BoxStateCause,
  ) {}
}
