/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  BadRequestException,
  ConflictException,
  ForbiddenException,
  Injectable,
  NotFoundException,
} from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { InjectRepository } from '@nestjs/typeorm'
import { In, Repository } from 'typeorm'
import { CreateOrganizationRoleDto } from '../dto/create-organization-role.dto'
import { splitResourcePermissions } from '../dto/proxy-permissions.dto'
import { UpdateOrganizationRoleDto } from '../dto/update-organization-role.dto'
import { OrganizationRole } from '../entities/organization-role.entity'
import { OrganizationResourcePermission } from '../enums/organization-resource-permission.enum'
import { invalidateMembershipAccessCaches, OrganizationMembershipReference } from './organization-access-cache.service'

// Thrown inside the delete transaction so the assignment rows it already removed are
// rolled back and the whole delete is retried.
class AssignmentLanded extends Error {}

// The two foreign keys that reference organization_role(id), both ON DELETE NO ACTION.
const ROLE_ASSIGNMENT_FOREIGN_KEYS = new Set([
  'organization_role_assignment_roleId_fk',
  'organization_role_assignment_invitation_roleId_fk',
])

/**
 * An assignment inserted while the role delete was running: its transaction held the
 * role's key share, so the delete waited for it and then removed the role without
 * re-evaluating the conditional, and the foreign key fired once the insert committed.
 */
function isConcurrentAssignment(error: unknown): boolean {
  const driverError = (error as { driverError?: { code?: string; constraint?: string } })?.driverError
  return driverError?.code === '23503' && ROLE_ASSIGNMENT_FOREIGN_KEYS.has(driverError.constraint ?? '')
}

@Injectable()
export class OrganizationRoleService {
  @InjectRedis() private readonly redis: Redis

  constructor(
    @InjectRepository(OrganizationRole)
    private readonly organizationRoleRepository: Repository<OrganizationRole>,
  ) {}

  async create(
    organizationId: string,
    createOrganizationRoleDto: CreateOrganizationRoleDto,
  ): Promise<OrganizationRole> {
    const role = new OrganizationRole()
    role.organizationId = organizationId
    role.name = createOrganizationRoleDto.name
    role.description = createOrganizationRoleDto.description
    role.permissions = rolePermissions(
      createOrganizationRoleDto.permissions,
      createOrganizationRoleDto.proxyPermissions,
    )
    return this.organizationRoleRepository.save(role)
  }

  async findAll(organizationId: string): Promise<OrganizationRole[]> {
    return this.organizationRoleRepository.find({
      where: [{ organizationId }, { isGlobal: true }],
      order: {
        id: 'ASC',
      },
    })
  }

  async findByIds(roleIds: string[]): Promise<OrganizationRole[]> {
    if (roleIds.length === 0) {
      return []
    }

    return this.organizationRoleRepository.find({
      where: {
        id: In(roleIds),
      },
    })
  }

  async update(
    organizationId: string,
    roleId: string,
    updateOrganizationRoleDto: UpdateOrganizationRoleDto,
  ): Promise<OrganizationRole> {
    if (!organizationId || !roleId) {
      throw new NotFoundException('Organization role not found')
    }

    const { saved, users } = await this.organizationRoleRepository.manager.transaction(async (manager) => {
      const roles = manager.getRepository(OrganizationRole)
      const role = await roles.findOne({
        where: [
          { id: roleId, organizationId },
          { id: roleId, isGlobal: true },
        ],
        lock: { mode: 'for_no_key_update' },
      })

      if (!role) {
        throw new NotFoundException(`Organization role with ID ${roleId} not found`)
      }

      if (role.isGlobal) {
        throw new ForbiddenException('Global roles cannot be updated')
      }

      role.name = updateOrganizationRoleDto.name
      role.description = updateOrganizationRoleDto.description
      role.permissions = rolePermissions(
        updateOrganizationRoleDto.permissions,
        updateOrganizationRoleDto.proxyPermissions ?? splitResourcePermissions(role.permissions).proxyPermissions,
      )

      const saved = await roles.save(role)
      const users = await roles.createQueryBuilder().relation(OrganizationRole, 'users').of(role.id).loadMany()
      return { saved, users }
    })
    await invalidateMembershipAccessCaches(this.redis, users)
    return saved
  }

  async delete(organizationId: string, roleId: string): Promise<void> {
    if (!organizationId || !roleId) {
      throw new NotFoundException('Organization role not found')
    }

    const role = await this.organizationRoleRepository.findOne({
      where: [
        { id: roleId, organizationId },
        { id: roleId, isGlobal: true },
      ],
    })

    if (!role) {
      throw new NotFoundException(`Organization role with ID ${roleId} not found`)
    }

    if (role.isGlobal) {
      throw new ForbiddenException('Global roles cannot be deleted')
    }

    await invalidateMembershipAccessCaches(this.redis, await this.deleteAssignmentsThenRole(role.id))
  }

  /**
   * Removes the role's assignments and then the role itself in one transaction and
   * returns the memberships that lost the role, so their caches drop with it. The
   * role delete is conditional on no assignment remaining, and an assignment that
   * lands while the delete runs is rolled back and retried so it is removed and
   * reported as well: one committed between the two statements leaves the conditional
   * at zero rows, and one still uncommitted at that point makes the role's foreign key
   * fire once it commits, because the delete waits on its key share and does not
   * re-evaluate the conditional. No lock is taken on the role row, so a concurrent
   * updateAccess, whose insert takes the role's key share, cannot deadlock with this;
   * an insert that arrives after the role row is deleted fails its own foreign key.
   */
  private async deleteAssignmentsThenRole(roleId: string): Promise<OrganizationMembershipReference[]> {
    for (let attempt = 0; ; attempt++) {
      const revoked = await this.organizationRoleRepository.manager
        .transaction(async (manager) => {
          // A DELETE ... RETURNING comes back from the driver as [rows, rowCount].
          const [memberships] = (await manager.query(
            `DELETE FROM organization_role_assignment WHERE "roleId" = $1 RETURNING "organizationId", "userId"`,
            [roleId],
          )) as [OrganizationMembershipReference[], number]
          await manager.query(`DELETE FROM organization_role_assignment_invitation WHERE "roleId" = $1`, [roleId])
          const [gone] = (await manager.query(
            `DELETE FROM organization_role
           WHERE id = $1
             AND NOT EXISTS (SELECT 1 FROM organization_role_assignment WHERE "roleId" = $1)
             AND NOT EXISTS (SELECT 1 FROM organization_role_assignment_invitation WHERE "roleId" = $1)
           RETURNING id`,
            [roleId],
          )) as [Array<{ id: string }>, number]
          if (gone.length === 0) throw new AssignmentLanded()
          return memberships
        })
        .catch((error: unknown) => {
          if (error instanceof AssignmentLanded || isConcurrentAssignment(error)) return null
          throw error
        })
      if (revoked) return revoked
      // A concurrent delete already removed the role and invalidated its memberships.
      if (!(await this.organizationRoleRepository.existsBy({ id: roleId }))) return []
      if (attempt >= 2) throw new ConflictException('The role is being assigned; retry the delete')
    }
  }
}

function rolePermissions(
  permissions: OrganizationResourcePermission[],
  proxyPermissions: OrganizationResourcePermission[] = [],
): OrganizationResourcePermission[] {
  if (permissions.length === 0 && proxyPermissions.length === 0) {
    throw new BadRequestException(['permissions should not be empty'])
  }

  return [...permissions, ...proxyPermissions]
}
