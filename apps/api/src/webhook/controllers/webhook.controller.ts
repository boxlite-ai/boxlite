/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Controller,
  Post,
  Get,
  Body,
  Param,
  UseGuards,
  HttpStatus,
  NotFoundException,
  ForbiddenException,
} from '@nestjs/common'
import { ApiTags, ApiOperation, ApiParam, ApiResponse, ApiBearerAuth, ApiHeader } from '@nestjs/swagger'
import { WebhookService } from '../services/webhook.service'
import { WebhookManagementGuard } from '../guards/webhook-management.guard'
import { SendWebhookDto } from '../dto/send-webhook.dto'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { CustomHeaders } from '../../common/constants/header.constants'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { OrganizationAccessGuard } from '../../organization/guards/organization-access.guard'
import { RequiredSystemRole } from '../../common/decorators/required-role.decorator'
import { SystemRole } from '../../user/enums/system-role.enum'
import { Audit, TypedRequest } from '../../audit/decorators/audit.decorator'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditTarget } from '../../audit/enums/audit-target.enum'
import { AuthContext } from '../../common/decorators/auth-context.decorator'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { WebhookAppPortalAccessDto } from '../dto/webhook-app-portal-access.dto'
import { WebhookInitializationStatusDto } from '../dto/webhook-initialization-status.dto'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'

const webhookAccessDenied = {
  status: HttpStatus.FORBIDDEN,
  description: 'Requires an organization owner session, a key with write:webhooks, or a system administrator key',
}

const webhooksDisabled = {
  status: HttpStatus.SERVICE_UNAVAILABLE,
  description: 'Webhooks are disabled on this deployment (webhooks_disabled)',
}

@ApiTags('webhooks')
@Controller('webhooks')
@ApiHeader(CustomHeaders.ORGANIZATION_ID)
@UseGuards(CombinedAuthGuard, SystemActionGuard, OrganizationAccessGuard, AuthenticatedRateLimitGuard)
@ApiBearerAuth()
export class WebhookController {
  constructor(private readonly webhookService: WebhookService) {}

  @Post('organizations/:organizationId/app-portal-access')
  @RequiredSystemRole(SystemRole.ADMIN)
  @ApiResponse({ status: 403, description: 'Requires a system administrator API key' })
  @ApiParam({ name: 'organizationId', type: String })
  @ApiOperation({ summary: 'Get portal access with a system administrator API key' })
  @ApiResponse({
    status: HttpStatus.OK,
    description: 'App Portal access generated successfully',
    type: WebhookAppPortalAccessDto,
  })
  @ApiResponse(webhooksDisabled)
  async getAppPortalAccess(@AuthContext() auth: OrganizationAuthContext): Promise<WebhookAppPortalAccessDto> {
    if (!auth.apiKey) throw new ForbiddenException('Requires a system administrator API key')
    return this.webhookService.getAppPortalAccess(auth.organization)
  }

  @Post('organizations/:organizationId/send')
  @ApiParam({ name: 'organizationId', type: String })
  @ApiOperation({ summary: 'Send a webhook message to an organization' })
  @ApiResponse({
    status: HttpStatus.OK,
    description: 'Webhook message sent successfully',
  })
  @RequiredSystemRole(SystemRole.ADMIN)
  @Audit({
    action: AuditAction.SEND_WEBHOOK_MESSAGE,
    targetType: AuditTarget.ORGANIZATION,
    targetIdFromRequest: (req) => req.params.organizationId,
    requestMetadata: {
      body: (req: TypedRequest<SendWebhookDto>) => ({
        eventType: req.body?.eventType,
        payload: req.body?.payload,
        eventId: req.body?.eventId,
      }),
    },
  })
  async sendWebhook(
    @AuthContext() auth: OrganizationAuthContext,
    @Body() sendWebhookDto: SendWebhookDto,
  ): Promise<void> {
    await this.webhookService.sendWebhook(
      auth.organization.id,
      sendWebhookDto.eventType,
      sendWebhookDto.payload,
      sendWebhookDto.eventId,
    )
  }

  @Get('organizations/:organizationId/messages/:messageId/attempts')
  // Declare both parameters together so generated clients take organizationId first.
  @ApiParam({ name: 'messageId', type: String })
  @ApiParam({ name: 'organizationId', type: String })
  @ApiOperation({ summary: 'Get delivery attempts for a webhook message' })
  @ApiResponse({
    status: HttpStatus.OK,
    description: 'List of delivery attempts',
    type: [Object],
  })
  @ApiResponse(webhooksDisabled)
  @RequiredSystemRole(SystemRole.ADMIN)
  async getMessageAttempts(
    @AuthContext() auth: OrganizationAuthContext,
    @Param() { messageId }: { messageId: string },
  ): Promise<any[]> {
    return this.webhookService.getMessageAttempts(auth.organization.id, messageId)
  }

  @Get('status')
  @ApiOperation({ summary: 'Get webhook service status' })
  @ApiResponse({
    status: HttpStatus.OK,
    description: 'Webhook service status',
    schema: {
      type: 'object',
      properties: {
        enabled: { type: 'boolean' },
      },
    },
  })
  @RequiredSystemRole(SystemRole.ADMIN)
  async getStatus(): Promise<{ enabled: boolean }> {
    return {
      enabled: this.webhookService.isEnabled(),
    }
  }

  @Get('organizations/:organizationId/initialization-status')
  @UseGuards(WebhookManagementGuard)
  @ApiResponse(webhookAccessDenied)
  @ApiParam({ name: 'organizationId', type: String })
  @ApiOperation({ summary: 'Resolve the Svix application for older clients', deprecated: true })
  @ApiResponse({
    status: HttpStatus.OK,
    description: 'Webhook initialization status',
    type: WebhookInitializationStatusDto,
  })
  @ApiResponse({
    status: HttpStatus.NOT_FOUND,
    description: 'Webhook initialization status not found',
  })
  async getInitializationStatus(@AuthContext() auth: OrganizationAuthContext): Promise<WebhookInitializationStatusDto> {
    if (!this.webhookService.isEnabled()) throw new NotFoundException('Webhook initialization status not found')
    const application = await this.webhookService.getOrCreateApplication(auth.organization)
    return WebhookInitializationStatusDto.fromApplication(auth.organization.id, application)
  }

  @Post('organizations/:organizationId/initialize')
  @ApiParam({ name: 'organizationId', type: String })
  @ApiOperation({ summary: 'Ensure a Svix application exists for older clients', deprecated: true })
  @ApiResponse({
    status: HttpStatus.CREATED,
    description: 'Webhooks initialized successfully',
  })
  @ApiResponse({
    status: HttpStatus.FORBIDDEN,
    description: 'User does not have access to this organization',
  })
  @ApiResponse({
    status: HttpStatus.NOT_FOUND,
    description: 'Organization not found',
  })
  @ApiResponse(webhooksDisabled)
  @RequiredSystemRole(SystemRole.ADMIN)
  @Audit({
    action: AuditAction.INITIALIZE_WEBHOOKS,
    targetType: AuditTarget.ORGANIZATION,
    targetIdFromRequest: (req) => req.params.organizationId,
  })
  async initializeWebhooks(@AuthContext() auth: OrganizationAuthContext): Promise<void> {
    await this.webhookService.getOrCreateApplication(auth.organization)
  }
}
