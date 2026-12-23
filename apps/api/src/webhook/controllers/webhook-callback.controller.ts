/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import {
  BadRequestException,
  Body,
  Controller,
  Delete,
  Get,
  Header,
  HttpCode,
  Param,
  Post,
  Put,
  Res,
  UseGuards,
} from '@nestjs/common'
import {
  ApiBearerAuth,
  ApiExcludeEndpoint,
  ApiHeader,
  ApiOperation,
  ApiParam,
  ApiResponse,
  ApiTags,
} from '@nestjs/swagger'
import { isUUID } from 'class-validator'
import type { Response } from 'express'
import { Audit } from '../../audit/decorators/audit.decorator'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { CustomHeaders } from '../../common/constants/header.constants'
import { AuthContext } from '../../common/decorators/auth-context.decorator'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import type { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { OrganizationAccessGuard } from '../../organization/guards/organization-access.guard'
import {
  SaveWebhookCallbackDto,
  WebhookCallbackDto,
  WebhookCallbackTestDto,
  WebhookSigningSecretDto,
} from '../dto/webhook-callback.dto'
import { WebhookManagementGuard } from '../guards/webhook-management.guard'
import { WebhookCallbackService } from '../services/webhook-callback.service'

const auditCallback = (action: AuditAction) =>
  Audit({
    action,
    targetType: AuditTarget.ORGANIZATION,
    targetIdFromRequest: (req) => req.params.organizationId,
    errorMessage: 'Webhook callback operation failed',
  })

@ApiTags('webhooks')
@ApiBearerAuth()
@ApiHeader(CustomHeaders.ORGANIZATION_ID)
@ApiParam({ name: 'organizationId', type: String })
@ApiResponse({
  status: 403,
  description: 'Requires an organization owner, a key with write:webhooks, or a system administrator key',
})
@ApiResponse({ status: 409, description: 'Callback configuration conflict' })
@ApiResponse({ status: 503, description: 'Webhooks are disabled or temporarily unavailable' })
@Controller('webhooks/organizations/:organizationId/callback')
@UseGuards(
  CombinedAuthGuard,
  SystemActionGuard,
  OrganizationAccessGuard,
  AuthenticatedRateLimitGuard,
  WebhookManagementGuard,
)
export class WebhookCallbackController {
  constructor(private readonly callbacks: WebhookCallbackService) {}

  @Get()
  @Header('Cache-Control', 'no-store')
  @ApiOperation({ summary: 'Get the organization webhook callback', operationId: 'getWebhookCallback' })
  @ApiResponse({ status: 200, type: WebhookCallbackDto })
  get(@AuthContext() auth: OrganizationAuthContext) {
    return this.callbacks.get(auth.organization)
  }

  @Put()
  @auditCallback(AuditAction.SAVE_WEBHOOK_CALLBACK)
  @Header('Cache-Control', 'no-store')
  @ApiOperation({ summary: 'Create or update the single organization callback', operationId: 'saveWebhookCallback' })
  @ApiResponse({ status: 200, type: WebhookCallbackDto })
  @ApiResponse({ status: 202, type: WebhookCallbackDto, description: 'Synchronization pending' })
  @ApiResponse({ status: 400, description: 'Expected a public HTTPS callback URL' })
  async save(
    @AuthContext() auth: OrganizationAuthContext,
    @Body() body: SaveWebhookCallbackDto,
    @Res({ passthrough: true }) response: Response,
  ) {
    const callback = await this.callbacks.save(auth.organization, body.url)
    if (callback.status === 'pending') response.status(202)
    return callback
  }

  @Delete()
  @HttpCode(204)
  @auditCallback(AuditAction.DELETE_WEBHOOK_CALLBACK)
  @ApiOperation({ summary: 'Remove the organization callback', operationId: 'deleteWebhookCallback' })
  @ApiResponse({ status: 204, description: 'Callback removed' })
  remove(@AuthContext() auth: OrganizationAuthContext) {
    return this.callbacks.remove(auth.organization)
  }

  @Post('test')
  @HttpCode(202)
  @auditCallback(AuditAction.TEST_WEBHOOK_CALLBACK)
  @ApiOperation({ summary: 'Send a signed test to the saved callback', operationId: 'testWebhookCallback' })
  @ApiResponse({ status: 202, type: WebhookCallbackTestDto })
  @ApiResponse({ status: 429, description: 'Wait before sending another test' })
  test(@AuthContext() auth: OrganizationAuthContext) {
    return this.callbacks.test(auth.organization)
  }

  @Get('tests/:testId')
  @ApiParam({ name: 'testId', type: String, format: 'uuid' })
  @ApiParam({ name: 'organizationId', type: String })
  @Header('Cache-Control', 'no-store')
  @ApiOperation({ summary: 'Get a callback test delivery result', operationId: 'getWebhookCallbackTest' })
  @ApiResponse({ status: 200, type: WebhookCallbackTestDto })
  @ApiResponse({ status: 404, description: 'Unknown, expired or superseded test' })
  result(@AuthContext() auth: OrganizationAuthContext, @Param() { testId }: { testId: string }) {
    if (!isUUID(testId, 4)) throw new BadRequestException('Invalid test ID')
    return this.callbacks.result(auth.organization.id, testId)
  }

  @Get('messages')
  @ApiExcludeEndpoint()
  @Header('Cache-Control', 'no-store')
  messages(@AuthContext() auth: OrganizationAuthContext) {
    return this.callbacks.messages(auth.organization.id)
  }

  @Get('signing-secret')
  @Header('Cache-Control', 'no-store')
  @auditCallback(AuditAction.VIEW_WEBHOOK_SIGNING_SECRET)
  @ApiOperation({ summary: 'Reveal the callback signing secret', operationId: 'getWebhookSigningSecret' })
  @ApiResponse({ status: 200, type: WebhookSigningSecretDto })
  secret(@AuthContext() auth: OrganizationAuthContext) {
    return this.callbacks.secret(auth.organization)
  }
}
