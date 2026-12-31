/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CanActivate, Injectable, ExecutionContext, ForbiddenException, Logger, Type } from '@nestjs/common'
import { GUARDS_METADATA } from '@nestjs/common/constants'
import { Reflector } from '@nestjs/core'
import { OrganizationAccessGuard } from './organization-access.guard'
import { RequiredOrganizationResourcePermissions } from '../decorators/required-organization-resource-permissions.decorator'
import { OrganizationMemberRole } from '../enums/organization-member-role.enum'
import { OrganizationService } from '../services/organization.service'
import { OrganizationUserService } from '../services/organization-user.service'
import { BaseAuthContext, OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { SystemRole } from '../../user/enums/system-role.enum'
import { isRunnerContext } from '../../common/interfaces/runner-context.interface'
import { isProxyContext } from '../../common/interfaces/proxy-context.interface'
import { isRegionProxyContext } from '../../common/interfaces/region-proxy.interface'
import { OR_GUARD_INNER_GUARDS } from '../../auth/or.guard'
import {
  APP_HOSTING_PERMISSIONS,
  organizationAllowsPermission,
  OrganizationResourcePermission,
} from '../enums/organization-resource-permission.enum'
import { CURRENT_ORGANIZATION_PERMISSIONS } from '../decorators/current-organization-permissions.decorator'

import { isProxyPermission } from '../dto/proxy-permissions.dto'

export const ProxyBoxWrite = Reflector.createDecorator<'create' | 'outbound' | 'start'>()

// Machine identities carry no organization — ApiKeyStrategy mints a bare
// { role } context for the runner, the proxy and the region proxy — so
// organization-scoped access can never be satisfied by one. A handler opts a
// machine role in by declaring one of that role's own guards; guards are matched
// by name because importing them here would close a module cycle.
//
// `ProxyGuard` alone speaks for the proxy. BoxAccessGuard admits any proxy
// context for any box, so listing it under the proxy would widen every route
// that uses it, not just the routes meant for the proxy.
const MACHINE_ROLE_RESOURCE_GUARD_NAMES: ReadonlyArray<
  readonly [(user: BaseAuthContext) => boolean, ReadonlySet<string>]
> = [
  [isRunnerContext, new Set(['RunnerAuthGuard', 'BoxAccessGuard'])],
  [isProxyContext, new Set(['ProxyGuard'])],
  [isRegionProxyContext, new Set(['RegionBoxAccessGuard'])],
]

@Injectable()
export class OrganizationResourceActionGuard extends OrganizationAccessGuard {
  protected readonly logger = new Logger(OrganizationResourceActionGuard.name)

  constructor(
    organizationService: OrganizationService,
    organizationUserService: OrganizationUserService,
    private readonly reflector: Reflector,
  ) {
    super(organizationService, organizationUserService)
  }
  async canActivate(context: ExecutionContext): Promise<boolean> {
    const request = context.switchToHttp().getRequest()
    if (this.handlerAllowsMachineResourceAccess(context, request.user)) {
      return true
    }

    const requiredPermissions =
      this.reflector.get(RequiredOrganizationResourcePermissions, context.getHandler()) ||
      this.reflector.get(RequiredOrganizationResourcePermissions, context.getClass())
    const write = this.reflector.get(ProxyBoxWrite, context.getHandler())
    const proxyRequest =
      requiredPermissions?.some(isProxyPermission) ||
      write === 'outbound' ||
      write === 'start' ||
      (write === 'create' &&
        (request.body?.network?.outbound?.proxy !== undefined || request.body?.checkpoint_id !== undefined))
    const currentPermissions =
      proxyRequest ||
      this.reflector.getAllAndOverride<boolean>(CURRENT_ORGANIZATION_PERMISSIONS, [
        context.getHandler(),
        context.getClass(),
      ]) === true
    const canActivate = await super.canActivate(context, currentPermissions)

    // TODO: initialize authContext safely
    const authContext: OrganizationAuthContext = request.user
    if (!authContext) {
      return false
    }

    if (proxyRequest) {
      if (!canActivate || !requiredPermissions?.length) return false
      await this.organizationUserService.assertProxyAccess(authContext, requiredPermissions)
      return true
    }

    // A system admin is not organization-scoped, so it is admitted here, before
    // the `super.canActivate` result is consulted — even when the organization
    // cannot be resolved. The policy helper repeats the check for its non-guard
    // callers.
    if (authContext.role === SystemRole.ADMIN && !currentPermissions) {
      return true
    }

    if (!canActivate) {
      return false
    }

    if (requiredPermissions && !hasOrganizationResourcePermissions(authContext, requiredPermissions)) {
      throw new ForbiddenException({ message: 'Forbidden resource', code: 'permission_denied' })
    }
    return true
  }

  private handlerAllowsMachineResourceAccess(context: ExecutionContext, user: BaseAuthContext | undefined): boolean {
    if (!user) {
      return false
    }

    const allowedGuardNames = MACHINE_ROLE_RESOURCE_GUARD_NAMES.find(([isRole]) => isRole(user))?.[1]
    if (!allowedGuardNames) {
      return false
    }

    const guards =
      this.reflector.getAllAndMerge<Array<unknown>>(GUARDS_METADATA, [context.getHandler(), context.getClass()]) ?? []
    return guards.some((guard) => this.guardAllowsResourceAccess(guard, allowedGuardNames))
  }

  private guardAllowsResourceAccess(guard: unknown, allowedGuardNames: ReadonlySet<string>): boolean {
    if (allowedGuardNames.has(this.guardName(guard))) {
      return true
    }

    const innerGuards = (guard as { [OR_GUARD_INNER_GUARDS]?: Type<CanActivate>[] })?.[OR_GUARD_INNER_GUARDS]
    return innerGuards?.some((innerGuard) => this.guardAllowsResourceAccess(innerGuard, allowedGuardNames)) ?? false
  }

  private guardName(guard: unknown): string {
    return typeof guard === 'function' ? guard.name : ''
  }
}

// The fields the resource-permission policy reads, so a caller without a full
// OrganizationAuthContext — the WS `/attach` path — can build a subject from the
// user's system role, its membership, and its API key.
export type OrganizationResourcePermissionSubject = Pick<
  OrganizationAuthContext,
  'role' | 'organizationUser' | 'apiKey'
> &
  Partial<Pick<OrganizationAuthContext, 'organization' | 'organizationId'>>

// Single source of truth for "does this credential hold the required resource
// permissions", shared by OrganizationResourceActionGuard, box volume-attach,
// and the WS attach path so the three cannot drift.
export function hasOrganizationResourcePermissions(
  subject: OrganizationResourcePermissionSubject,
  required: OrganizationResourcePermission[],
): boolean {
  const appScopes = required.filter((scope) => APP_HOSTING_PERMISSIONS.includes(scope))
  if (appScopes.some((scope) => !organizationAllowsPermission(scope, subject.organization?.appHostingPermissions)))
    return false
  if (
    appScopes.length &&
    subject.apiKey &&
    (!subject.organizationUser ||
      subject.apiKey.organizationId !== subject.organizationId ||
      appScopes.some((scope) => !subject.apiKey.permissions?.includes(scope)))
  )
    return false
  if (subject.role === SystemRole.ADMIN) return true
  if (!subject.organizationUser) return false
  if (subject.organizationUser.role === OrganizationMemberRole.OWNER && !subject.apiKey) return true

  const held = new Set(
    subject.apiKey
      ? subject.apiKey.permissions
      : (subject.organizationUser.assignedRoles ?? []).flatMap((role) => role.permissions),
  )

  return required.every((permission) => held.has(permission))
}
