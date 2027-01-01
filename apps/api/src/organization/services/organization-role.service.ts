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
import { EventEmitter2 } from '@nestjs/event-emitter'
import { InjectRepository } from '@nestjs/typeorm'
import { EntityManager, In, Not, Repository } from 'typeorm'
import { OrganizationEvents } from '../constants/organization-events.constant'
import { CreateOrganizationRoleDto } from '../dto/create-organization-role.dto'
import { splitResourcePermissions } from '../dto/proxy-permissions.dto'
import { UpdateOrganizationRoleDto } from '../dto/update-organization-role.dto'
import { Organization } from '../entities/organization.entity'
import { OrganizationRole } from '../entities/organization-role.entity'
import { OrganizationUser } from '../entities/organization-user.entity'
import { OrganizationMemberRole } from '../enums/organization-member-role.enum'
import {
  isCurrentResourcePermission,
  OrganizationResourcePermission,
} from '../enums/organization-resource-permission.enum'
import { OrganizationResourcePermissionsUnassignedEvent } from '../events/organization-resource-permissions-unassigned.event'
import { invalidateMembershipAccessCaches, OrganizationMembershipReference } from './organization-access-cache.service'

// Thrown inside the delete transaction so the assignment rows it already removed are
// rolled back and the whole delete is retried.
class AssignmentLanded extends Error {}

interface RoleChange {
  /** The memberships that held the role. */
  memberships: OrganizationMembershipReference[]
  lost: OrganizationResourcePermissionsUnassignedEvent[]
}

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
    private readonly eventEmitter: EventEmitter2,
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

    const { saved, ...change } = await this.organizationRoleRepository.manager.transaction(async (em) => {
      await this.takeTurn(em, organizationId)
      const role = await em.findOne(OrganizationRole, {
        where: [
          { id: roleId, organizationId },
          { id: roleId, isGlobal: true },
        ],
        relations: { users: true },
      })

      if (!role) {
        throw new NotFoundException(`Organization role with ID ${roleId} not found`)
      }

      if (role.isGlobal) {
        throw new ForbiddenException('Global roles cannot be updated')
      }

      const { name, description, proxyPermissions } = updateOrganizationRoleDto
      const permissions = rolePermissions(
        updateOrganizationRoleDto.permissions,
        proxyPermissions ?? splitResourcePermissions(role.permissions).proxyPermissions,
      )
      const removed = role.permissions.filter((permission) => !permissions.includes(permission))
      // `save()` reconciles a loaded `users` array against organization_role_assignment,
      // undoing every assignment change made since the read above; only scalar columns
      // may reach it. The array just names the memberships that the change affects.
      const { users: memberships, ...scalars } = role
      const saved = await em.save(OrganizationRole, { ...scalars, name, description, permissions })
      return { saved, memberships, lost: await this.announceLost(em, organizationId, memberships, removed) }
    })
    await this.clearCaches(change)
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

    await this.clearCaches(await this.deleteAssignmentsThenRole(organizationId, role.id))
  }

  /**
   * Makes role changes in one organization wait for each other. Two at once could each count on the role that the
   * other is changing, and leave a member's keys alone. The lock lets rows that reference the organization through.
   */
  private async takeTurn(em: EntityManager, organizationId: string): Promise<void> {
    await em.findOne(Organization, {
      select: { id: true },
      where: { id: organizationId },
      lock: { mode: 'for_no_key_update' },
    })
  }

  /** Call once the role is changed. Listeners delete what a member's lost permissions gave, in the same transaction. */
  private async announceLost(
    em: EntityManager,
    organizationId: string,
    memberships: OrganizationMembershipReference[],
    removed: OrganizationResourcePermission[],
  ): Promise<OrganizationResourcePermissionsUnassignedEvent[]> {
    if (!memberships.length || !removed.length) return []
    // An owner holds every permission without a role.
    const members = await em.find(OrganizationUser, {
      where: {
        organizationId,
        userId: In(memberships.map(({ userId }) => userId)),
        role: Not(OrganizationMemberRole.OWNER),
      },
      relations: { assignedRoles: true },
    })
    const events: OrganizationResourcePermissionsUnassignedEvent[] = []
    for (const { userId, assignedRoles } of members) {
      const held = new Set(assignedRoles.flatMap((role) => role.permissions))
      const lost = removed.filter((permission) => !held.has(permission))
      if (!lost.length) continue
      const event = new OrganizationResourcePermissionsUnassignedEvent(em, organizationId, userId, lost)
      await this.eventEmitter.emitAsync(OrganizationEvents.PERMISSIONS_UNASSIGNED, event)
      events.push(event)
    }
    return events
  }

  private async clearCaches({ memberships, lost }: RoleChange): Promise<void> {
    // Together, so that clearing keys does not lengthen the time in which the old membership can create a new one.
    await Promise.all([
      invalidateMembershipAccessCaches(this.redis, memberships),
      ...lost.map((event) => event.runAfterCommitTasks()),
    ])
  }

  /**
   * Removes the role's assignments and then the role itself in one transaction and
   * returns the memberships that lost the role and the permissions they lost with it. The
   * role delete is conditional on no assignment remaining, and an assignment that
   * lands while the delete runs is rolled back and retried so it is removed and
   * reported as well: one committed between the two statements leaves the conditional
   * at zero rows, and one still uncommitted at that point makes the role's foreign key
   * fire once it commits, because the delete waits on its key share and does not
   * re-evaluate the conditional. No lock is taken on the role row, so a concurrent
   * updateAccess, whose insert takes the role's key share, cannot deadlock with this;
   * an insert that arrives after the role row is deleted fails its own foreign key.
   */
  private async deleteAssignmentsThenRole(organizationId: string, roleId: string): Promise<RoleChange> {
    for (let attempt = 0; ; attempt++) {
      const revoked = await this.organizationRoleRepository.manager
        .transaction(async (manager) => {
          await this.takeTurn(manager, organizationId)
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
           RETURNING permissions::text[] AS permissions`,
            [roleId],
          )) as [Array<{ permissions: string[] }>, number]
          if (gone.length === 0) throw new AssignmentLanded()
          const removed = gone[0].permissions.filter(isCurrentResourcePermission)
          return { memberships, lost: await this.announceLost(manager, organizationId, memberships, removed) }
        })
        .catch((error: unknown) => {
          if (error instanceof AssignmentLanded || isConcurrentAssignment(error)) return null
          throw error
        })
      if (revoked) return revoked
      // A concurrent delete already removed the role and invalidated its memberships.
      if (!(await this.organizationRoleRepository.existsBy({ id: roleId }))) return { memberships: [], lost: [] }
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
