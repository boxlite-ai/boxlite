/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException, ForbiddenException, Injectable, NotFoundException } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { InjectRepository } from '@nestjs/typeorm'
import { In, Repository } from 'typeorm'
import { CreateOrganizationRoleDto } from '../dto/create-organization-role.dto'
import { UpdateOrganizationRoleDto } from '../dto/update-organization-role.dto'
import { OrganizationRole } from '../entities/organization-role.entity'
import { invalidateMembershipAccessCaches, OrganizationMembershipReference } from './organization-access-cache.service'

// Thrown inside the delete transaction so the assignment rows it already removed are
// rolled back and the whole delete is retried.
class AssignmentLanded extends Error {}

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
    role.permissions = createOrganizationRoleDto.permissions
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

    const role = await this.organizationRoleRepository.findOne({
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

    role.name = updateOrganizationRoleDto.name
    role.description = updateOrganizationRoleDto.description
    role.permissions = updateOrganizationRoleDto.permissions

    // `save()` reconciles a loaded `users` array against organization_role_assignment,
    // undoing every assignment change made since the read above; only scalar columns
    // may reach it. The array just names the memberships whose cached roles change.
    const { users, ...scalars } = role
    const saved = await this.organizationRoleRepository.save(scalars as OrganizationRole)
    await invalidateMembershipAccessCaches(this.redis, users ?? [])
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
   * role delete is conditional on no assignment remaining: one that lands between
   * the two statements leaves it at zero rows, which rolls the transaction back so
   * the retry removes that assignment too, instead of cascading a membership nobody
   * invalidates. No lock is taken on the
   * role row, so a concurrent updateAccess, whose insert takes the role's
   * foreign-key share, cannot deadlock with this; an insert that arrives after the
   * conditional delete fails its foreign key instead.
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
          if (error instanceof AssignmentLanded) return null
          throw error
        })
      if (revoked) return revoked
      // A concurrent delete already removed the role and invalidated its memberships.
      if (!(await this.organizationRoleRepository.existsBy({ id: roleId }))) return []
      if (attempt >= 2) throw new ConflictException('The role is being assigned; retry the delete')
    }
  }
}
