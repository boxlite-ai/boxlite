/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { EntityManager } from 'typeorm'
import { TransactionalEvent } from '../../common/events/transactional.event'

/** One sign-in was linked into another. Its memberships and API keys have moved, and `userId` no longer signs in. */
export class UserLinkedEvent extends TransactionalEvent {
  constructor(
    entityManager: EntityManager,
    public readonly userId: string,
  ) {
    super(entityManager)
  }
}
