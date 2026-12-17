import {
  Body,
  Controller,
  Get,
  NotFoundException,
  Param,
  ParseUUIDPipe,
  Put,
  Req,
  UseGuards,
  UsePipes,
  ValidationPipe,
} from '@nestjs/common'
import { ApiBearerAuth, ApiBody, ApiOkResponse, ApiOperation, ApiParam, ApiTags } from '@nestjs/swagger'
import type { Request } from 'express'
import { Audit, AUDIT_RESULT_METADATA } from '../../audit/decorators/audit.decorator'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { RequiredApiRole } from '../../common/decorators/required-role.decorator'
import { OrganizationService } from '../../organization/services/organization.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { AdminOrganizationRuntimeLogsDto } from '../dto/organization-runtime-logs.dto'

@ApiTags('admin')
@ApiBearerAuth()
@Controller('admin/organizations/:organizationId/runtime-logs')
@ApiParam({ name: 'organizationId', type: String, format: 'uuid' })
@UseGuards(CombinedAuthGuard, SystemActionGuard)
@RequiredApiRole([SystemRole.ADMIN])
@UsePipes(new ValidationPipe({ transform: true, whitelist: true, forbidNonWhitelisted: true }))
export class AdminOrganizationRuntimeLogsController {
  constructor(private readonly organizations: OrganizationService) {}

  @Get()
  @ApiOperation({
    operationId: 'adminGetOrganizationRuntimeLogs',
    summary: 'Read organization runtime logs allowlist',
  })
  @ApiOkResponse({ type: AdminOrganizationRuntimeLogsDto })
  async get(@Param('organizationId', ParseUUIDPipe) id: string): Promise<AdminOrganizationRuntimeLogsDto> {
    const organization = await this.organizations.findOne(id)
    if (!organization) throw new NotFoundException('Organization not found')
    return {
      mainLogsEnabled: organization.mainLogsEnabled === true,
      execLogsEnabled: organization.execLogsEnabled === true,
    }
  }

  @Put()
  @ApiBody({
    schema: {
      type: 'object',
      required: ['mainLogsEnabled', 'execLogsEnabled'],
      additionalProperties: false,
      properties: {
        mainLogsEnabled: {
          type: 'boolean',
          description: 'Collect non-TTY main process runtime logs for new boots in this organization.',
        },
        execLogsEnabled: {
          type: 'boolean',
          description: 'Collect non-TTY exec and SSH command runtime logs for new boots in this organization.',
        },
      },
    },
  })
  @ApiOperation({
    operationId: 'adminSetOrganizationRuntimeLogs',
    summary: 'Set organization runtime logs allowlist',
  })
  @ApiOkResponse({ type: AdminOrganizationRuntimeLogsDto })
  @Audit({
    action: AuditAction.UPDATE,
    targetType: AuditTarget.ORGANIZATION,
    organizationIdFromRequest: (req) => req.params.organizationId,
    targetIdFromRequest: (req) => req.params.organizationId,
    requestMetadata: { correlationId: (req) => req.get('X-Correlation-ID') },
  })
  async put(
    @Param('organizationId', ParseUUIDPipe) id: string,
    @Body() body: AdminOrganizationRuntimeLogsDto,
    @Req() request: Request,
  ): Promise<AdminOrganizationRuntimeLogsDto> {
    const change = await this.organizations.setRuntimeLogsPolicy(id, {
      mainLogsEnabled: body.mainLogsEnabled,
      execLogsEnabled: body.execLogsEnabled,
    })
    request[AUDIT_RESULT_METADATA] = change
    return change.after
  }
}
