// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { NotFoundException } from '@nestjs/common'
import type { Box } from '../entities/box.entity'

/**
 * A Box with an owner is private, because it can hold what its owner signed in to. Other members of
 * the organization, its owners included, can list, read and delete it. Every route that does more
 * calls this first, and answers as if the Box did not exist.
 */
export function assertCanUseBox(box: Pick<Box, 'ownerId'>, userId: string | undefined, boxIdOrName: string): void {
  if (box.ownerId && box.ownerId !== userId) {
    throw new NotFoundException(`Box with ID or name ${boxIdOrName} not found`)
  }
}
