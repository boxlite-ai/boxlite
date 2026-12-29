// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { EntityManager } from 'typeorm'

export class OrganizationMemberJoiningEvent {
  constructor(
    public readonly entityManager: EntityManager,
    public readonly organizationId: string,
  ) {}
}
