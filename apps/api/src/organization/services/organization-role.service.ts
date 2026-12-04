/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ForbiddenException, Injectable, NotFoundException } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import Redis from 'ioredis'
import { InjectRepository } from '@nestjs/typeorm'
import { In, Repository } from 'typeorm'
import { CreateOrganizationRoleDto } from '../dto/create-organization-role.dto'
import { UpdateOrganizationRoleDto } from '../dto/update-organization-role.dto'
import { OrganizationRole } from '../entities/organization-role.entity'
import { invalidateMembershipAccessCaches } from './organization-access-cache.service'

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
      relations: { users: true },
    })

    if (!role) {
      throw new NotFoundException(`Organization role with ID ${roleId} not found`)
    }

    if (role.isGlobal) {
      throw new ForbiddenException('Global roles cannot be deleted')
    }

    // `remove()` deletes the junction rows from the database state by itself; the
    // loaded `users` only names the memberships to invalidate.
    const { users, ...scalars } = role
    await this.organizationRoleRepository.remove(scalars as OrganizationRole)
    await invalidateMembershipAccessCaches(this.redis, users ?? [])
  }
}
