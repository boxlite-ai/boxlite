/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import {
  Controller,
  ForbiddenException,
  Get,
  Header,
  NotFoundException,
  Param,
  ServiceUnavailableException,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { AuthContext } from '../../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { CurrentOrganizationPermissions } from '../../organization/decorators/current-organization-permissions.decorator'
import { RequiredOrganizationResourcePermissions } from '../../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { OrganizationService } from '../../organization/services/organization.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { BoxSecret } from '../dto/box.dto'
import { BoxService } from '../services/box.service'
import { isBoxId } from '../utils/box-id.util'

// Legacy bindings can lack routing rules. Only project metadata from the stored JSON.
function bindingMetadata(secret: BoxSecret) {
  const hosts = secret?.hosts ?? []
  const headers = secret?.headers ?? {}
  if (
    typeof secret?.name !== 'string' ||
    !secret.name ||
    !Array.isArray(hosts) ||
    !hosts.every((host) => typeof host === 'string' && host) ||
    typeof headers !== 'object' ||
    Array.isArray(headers) ||
    !Object.values(headers).every((template) => typeof template === 'string')
  ) {
    throw new ServiceUnavailableException('Invalid Box secret metadata')
  }
  return { name: secret.name, hosts: [...hosts], headerNames: Object.keys(headers) }
}

@ApiExcludeController()
@Controller('box')
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard, AuthenticatedRateLimitGuard)
@CurrentOrganizationPermissions()
export class BoxSecretBindingsController {
  constructor(
    private readonly boxes: BoxService,
    private readonly organizations: OrganizationService,
  ) {}

  @Get(':boxId/secret-bindings')
  @Header('Cache-Control', 'private, no-store')
  @RequiredOrganizationResourcePermissions([OrganizationResourcePermission.READ_SECRETS])
  async list(@AuthContext() auth: OrganizationAuthContext, @Param('boxId') boxId: string) {
    const { role, organization, organizationId, apiKey } = auth
    if (role !== SystemRole.USER && role !== SystemRole.ADMIN) throw new ForbiddenException()
    if (!organizationId || organization?.id !== organizationId) throw new ForbiddenException()
    // A system administrator's key must also carry its own grant.
    if (
      apiKey &&
      (apiKey.organizationId !== organizationId ||
        !apiKey.permissions?.includes(OrganizationResourcePermission.READ_SECRETS))
    ) {
      throw new ForbiddenException()
    }
    this.organizations.assertOrganizationIsNotSuspended(organization)
    if (!isBoxId(boxId)) throw new NotFoundException()
    const box = await this.boxes.findOneByIdOrName(boxId, organizationId, false, undefined, false, 'id')
    if (box.organizationId !== organizationId || box.id !== boxId) throw new NotFoundException()
    if (!Array.isArray(box.secrets)) throw new ServiceUnavailableException('Invalid Box secret metadata')
    return box.secrets.map(bindingMetadata)
  }
}
