/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { Repository } from 'typeorm'
import type { Organization } from '../src/organization/entities/organization.entity'
import { OrganizationService } from '../src/organization/services/organization.service'

export function makeOrganizationService(
  repository: Repository<Organization> | { findOne: jest.Mock; update?: jest.Mock },
  redis?: { eval: () => Promise<number> },
): OrganizationService {
  const service = new OrganizationService(
    repository as Repository<Organization>,
    {} as never,
    {} as never,
    { getOrThrow: () => false, get: () => undefined } as never,
    {} as never,
    {} as never,
    {} as never,
  )
  if (redis) Object.assign(service, { redis })
  return service
}
