import {
  Body,
  Controller,
  Get,
  NotFoundException,
  Param,
  ParseUUIDPipe,
  Put,
  UseGuards,
  UsePipes,
  ValidationPipe,
} from '@nestjs/common'
import { ApiBearerAuth, ApiBody, ApiOkResponse, ApiOperation, ApiParam, ApiTags } from '@nestjs/swagger'
import { Audit, TypedRequest } from '../../audit/decorators/audit.decorator'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { RequiredApiRole } from '../../common/decorators/required-role.decorator'
import { OrganizationService } from '../../organization/services/organization.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { AdminOrganizationNativeVmmDto } from '../dto/organization-native-vmm.dto'

@ApiTags('admin')
@ApiBearerAuth()
@Controller('admin/organizations/:organizationId/native-vmm')
@ApiParam({ name: 'organizationId', type: String, format: 'uuid' })
@UseGuards(CombinedAuthGuard, SystemActionGuard)
@RequiredApiRole([SystemRole.ADMIN])
@UsePipes(new ValidationPipe({ transform: true, whitelist: true, forbidNonWhitelisted: true }))
export class AdminOrganizationNativeVmmController {
  constructor(private readonly organizations: OrganizationService) {}

  @Get()
  @ApiOperation({ operationId: 'adminGetOrganizationNativeVmm', summary: 'Read the Native VMM setting for new Boxes' })
  @ApiOkResponse({ type: AdminOrganizationNativeVmmDto })
  async get(@Param('organizationId', ParseUUIDPipe) id: string): Promise<AdminOrganizationNativeVmmDto> {
    const organization = await this.organizations.findOne(id)
    if (!organization) throw new NotFoundException('Organization not found')
    return { enabled: organization.nativeVmmEnabled }
  }

  @Put()
  @ApiBody({
    schema: {
      title: 'AdminSetOrganizationNativeVmmRequest',
      type: 'object',
      required: ['enabled'],
      additionalProperties: false,
      properties: {
        enabled: { type: 'boolean', description: 'Use the Native VMM for new Boxes in this organization.' },
      },
    },
  })
  @ApiOperation({ operationId: 'adminSetOrganizationNativeVmm', summary: 'Set the Native VMM policy for new Boxes' })
  @ApiOkResponse({ type: AdminOrganizationNativeVmmDto })
  @Audit({
    action: AuditAction.UPDATE,
    targetType: AuditTarget.ORGANIZATION,
    organizationIdFromRequest: (req) => req.params.organizationId,
    targetIdFromRequest: (req) => req.params.organizationId,
    requestMetadata: {
      nativeVmmEnabled: (req: TypedRequest<AdminOrganizationNativeVmmDto>) =>
        typeof req.body?.enabled === 'boolean' ? req.body.enabled : null,
    },
  })
  async put(
    @Param('organizationId', ParseUUIDPipe) id: string,
    @Body() body: AdminOrganizationNativeVmmDto,
  ): Promise<AdminOrganizationNativeVmmDto> {
    await this.organizations.setNativeVmmEnabled(id, body.enabled)
    return { enabled: body.enabled }
  }
}
