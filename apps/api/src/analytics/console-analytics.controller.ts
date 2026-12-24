/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import {
  BadRequestException,
  Body,
  Controller,
  Get,
  Param,
  HttpCode,
  ParseUUIDPipe,
  Post,
  Put,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { AuthGuard } from '@nestjs/passport'
import { IsBoolean, IsIn, IsISO8601, IsOptional, IsString, Matches, MaxLength, ValidateIf } from 'class-validator'
import {
  analyticsNoticeVersion,
  analyticsSettings,
  type AnalyticsSetting,
  billingTabs,
  consoleActions,
  consoleControls,
  consoleEventNames,
  consolePages,
  onboardingActions,
  validOnboardingInteraction,
  type ConsoleInteraction,
} from '../../../shared/console-analytics'
import { v5 } from 'uuid'
import {
  campaignLabel,
  signupSourceLifetimeMs,
  validSource,
  type SignupSource,
} from '../../../shared/signup-attribution'
import { RoutePath } from '../../../shared/console-routes'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import type { AuthContext as Principal } from '../common/interfaces/auth-context.interface'
import { AnalyticsService } from './services/analytics.service'
import { AnalyticsConsentService } from './services/analytics-consent.service'
import { HubSpotSignupService, hubspotVisitorToken } from './services/hubspot-signup.service'
import { logSignupAttribution, logSignupAttributionSkip, signupAttributionEvent } from './signup-attribution-log'

class ConsentChoice {
  /** Older Consoles send null for usage without recording. */
  @ValidateIf((_input, value) => value !== null) @IsBoolean() allowed: boolean | null
  @IsIn([analyticsNoticeVersion]) version: number
}

class PreferenceChange {
  @IsIn(analyticsSettings) setting: AnalyticsSetting
  @IsBoolean() enabled: boolean
  @IsIn([analyticsNoticeVersion]) version: number
}

class SignupSourceInput implements SignupSource {
  @IsString() @MaxLength(253) source: string
  @IsIn(['utm', 'ref', 'referrer']) kind: SignupSource['kind']
  @IsISO8601({ strict: true }) enteredAt: string
  @IsOptional() @Matches(campaignLabel) medium?: string
  @IsOptional() @Matches(campaignLabel) campaign?: string
  @IsOptional() @Matches(campaignLabel) content?: string
}

class HubSpotSignupInput {
  @Matches(hubspotVisitorToken) hutk: string
}

class ConsoleEvent {
  @IsIn(consoleEventNames) event: ConsoleInteraction['event']
  @IsIn(consolePages) page: RoutePath
  @IsISO8601({ strict: true }) occurredAt: string
  @IsOptional() @IsIn(consoleControls) control?: string
  @IsOptional() @IsIn(consolePages) destination?: RoutePath
  @IsOptional() @IsIn([...consoleActions, ...onboardingActions]) action?: string
  @ValidateIf((_input, value) => value !== undefined) @IsString() selection?: string
  @IsOptional() @IsIn(billingTabs) billingTab?: string
}

@ApiExcludeController()
@UseGuards(AuthGuard('jwt'))
@Controller('analytics')
export class ConsoleAnalyticsController {
  constructor(
    private readonly consent: AnalyticsConsentService,
    private readonly analytics: AnalyticsService,
    private readonly hubspot: HubSpotSignupService,
  ) {}

  @Get('consent')
  preference(@AuthContext() actor: Principal) {
    return this.consent.preference(actor.userId)
  }

  @Get('organizations/:organizationId/consent')
  async consolePreference(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) organizationId: string,
  ) {
    return this.consent.consolePreference(actor.userId, organizationId)
  }

  @Put('consent')
  decide(@AuthContext() actor: Principal, @Body() choice: ConsentChoice) {
    return this.consent.decide(actor.userId, choice.allowed)
  }

  @Put('preferences')
  setPreference(@AuthContext() actor: Principal, @Body() choice: PreferenceChange) {
    return this.consent.setPreference(actor.userId, choice.setting, choice.enabled)
  }

  @Post('signup-source')
  @HttpCode(204)
  async attributeSignup(@AuthContext() actor: Principal, @Body() input: SignupSourceInput) {
    if (!validSource(input.source, input.kind)) {
      logSignupAttributionSkip('invalid_source')
      throw new BadRequestException('Invalid signup source')
    }
    const enteredAt = new Date(input.enteredAt)
    const age = Date.now() - enteredAt.getTime()
    if (!Number.isFinite(age) || age < 0) return logSignupAttributionSkip('invalid_entry_time')
    if (age >= signupSourceLifetimeMs) return logSignupAttributionSkip('expired_entry_time')
    if (!this.analytics.enabled) return logSignupAttributionSkip('analytics_disabled')
    const organizationId = await this.consent.claimSignupOrganization(actor.userId, enteredAt)
    if (!organizationId) return logSignupAttributionSkip('claim_not_accepted')
    const sourceFields = {
      'signup.source': input.source.toLowerCase(),
      'signup.source_type': input.kind,
      ...(input.medium && { 'signup.medium': input.medium }),
      ...(input.campaign && { 'signup.campaign': input.campaign }),
    }
    logSignupAttribution({ outcome: 'received', ...sourceFields })
    this.analytics.capture(
      {
        event: signupAttributionEvent,
        distinctId: actor.userId,
        uuid: v5('boxlite:signup-attributed:' + actor.userId, v5.URL),
        groups: { organization: organizationId },
        properties: {
          ...sourceFields,
          ...(input.content && { 'signup.content': input.content }),
        },
      },
      { users: [actor.userId], organizations: [organizationId] },
    )
  }

  /** Links the new account's earlier boxlite.ai visits in HubSpot, under the signup attribution choice. */
  @Post('organizations/:organizationId/hubspot-signup')
  @HttpCode(204)
  async linkHubSpotSignup(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) organizationId: string,
    @Body() input: HubSpotSignupInput,
  ) {
    if (!this.hubspot.enabled) return
    const { signupEnabled } = await this.consent.consolePreference(actor.userId, organizationId)
    if (signupEnabled) await this.hubspot.link(actor.userId, input.hutk)
  }

  @Post('organizations/:organizationId/console-events')
  @HttpCode(204)
  async record(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) organizationId: string,
    @Body() input: ConsoleEvent,
  ) {
    await this.consent.requireMember(actor.userId, organizationId)
    if (input.event === 'console_onboarding_step') {
      if (input.destination !== undefined || input.billingTab !== undefined || !validOnboardingInteraction(input)) {
        throw new BadRequestException('Invalid onboarding interaction')
      }
    } else {
      if (input.selection !== undefined || (input.action && onboardingActions.includes(input.action))) {
        throw new BadRequestException('Invalid Console interaction')
      }
      if (input.event === 'console_control_click' && !input.control) throw new BadRequestException('Missing control')
    }
    this.analytics.capture(
      {
        event: input.event,
        distinctId: actor.userId,
        groups: { organization: organizationId },
        timestamp: new Date(input.occurredAt),
        properties: {
          $pathname: input.page,
          ...(input.page === RoutePath.BILLING && input.billingTab && { billing_tab: input.billingTab }),
          ...(input.event === 'console_control_click' && {
            control: input.control,
            action: input.action,
            destination: input.destination,
          }),
          ...(input.event === 'console_onboarding_step' && {
            action: input.action,
            ...(input.control && { control: input.control }),
            ...(input.selection && { selection: input.selection }),
          }),
        },
      },
      { users: [actor.userId], organizations: [organizationId] },
    )
  }
}
