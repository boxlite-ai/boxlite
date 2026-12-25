/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, CanActivate, ExecutionContext, NotFoundException, ForbiddenException } from '@nestjs/common'
import type { Request } from 'express'
import type { Box } from '../entities/box.entity'
import { BoxService } from '../services/box.service'
import { OrganizationAuthContext, BaseAuthContext } from '../../common/interfaces/auth-context.interface'
import { isRunnerContext, RunnerContext } from '../../common/interfaces/runner-context.interface'
import { SystemRole } from '../../user/enums/system-role.enum'
import { isProxyContext } from '../../common/interfaces/proxy-context.interface'
import { isRegionProxyContext, RegionProxyContext } from '../../common/interfaces/region-proxy.interface'
import { assertCanUseBox } from '../utils/box-owner.util'

export const ACTIVITY_BOX = Symbol('activityBox')
export type ActivityRequest = Request & { [ACTIVITY_BOX]?: Pick<Box, 'organizationId' | 'autoStop' | 'autoDelete'> }
export const BOX_ACCESS_SNAPSHOT = Symbol('box-access-snapshot')

@Injectable()
export class BoxAccessGuard implements CanActivate {
  constructor(private readonly boxService: BoxService) {}

  async canActivate(context: ExecutionContext): Promise<boolean> {
    const request = context.switchToHttp().getRequest()
    // TODO: remove deprecated request.params.workspaceId param once we remove the deprecated workspace controller
    const boxIdOrName: string =
      request.params.boxIdOrName || request.params.boxId || request.params.id || request.params.workspaceId

    // TODO: initialize authContext safely
    const authContext: BaseAuthContext = request.user

    try {
      switch (true) {
        case isRunnerContext(authContext): {
          // For runner authentication, verify that the runner ID matches the box's runner ID
          const runnerContext = authContext as RunnerContext
          const box = await this.boxService.findOneByIdOrName(boxIdOrName, undefined, true, undefined, false)
          if (box.runnerId !== runnerContext.runnerId) {
            throw new ForbiddenException('Runner ID does not match box runner ID')
          }
          request[BOX_ACCESS_SNAPSHOT] = box
          break
        }
        case isRegionProxyContext(authContext): {
          // For region proxy authentication, verify that the runner's region ID matches the region ID
          const regionContext = authContext as RegionProxyContext
          const boxRegionId = await this.boxService.getRegionId(boxIdOrName)
          if (boxRegionId !== regionContext.regionId) {
            throw new ForbiddenException(`Box region ID does not match region ${regionContext.role} region ID`)
          }
          break
        }
        case isProxyContext(authContext):
          return true
        default: {
          // For user/organization authentication, check organization access
          const orgAuthContext = authContext as OrganizationAuthContext
          const activity = Reflect.getMetadata(ACTIVITY_BOX, context.getHandler()) === true
          const box =
            activity || !['GET', 'HEAD'].includes(request.method)
              ? await this.boxService.findOneByIdOrName(boxIdOrName, orgAuthContext.organizationId)
              : undefined
          const boxOrganizationId =
            box?.organizationId ?? (await this.boxService.getOrganizationId(boxIdOrName, orgAuthContext.organizationId))
          if (activity) request[ACTIVITY_BOX] = box
          if (orgAuthContext.role !== SystemRole.ADMIN && boxOrganizationId !== orgAuthContext.organizationId) {
            throw new ForbiddenException('Request organization ID does not match resource organization ID')
          }
          if (box) {
            assertCanUseBox(box, orgAuthContext.userId, boxIdOrName)
            request[BOX_ACCESS_SNAPSHOT] = box
          }
        }
      }
      return true
    } catch (error) {
      if (error instanceof NotFoundException || error instanceof ForbiddenException) {
        throw new NotFoundException(`Box with ID or name ${boxIdOrName} not found`)
      }
      throw error
    }
  }
}
