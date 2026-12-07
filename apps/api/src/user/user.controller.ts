/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  BadRequestException,
  Body,
  Controller,
  Delete,
  ForbiddenException,
  Get,
  HttpStatus,
  Logger,
  NotFoundException,
  Param,
  Post,
  Req,
  UnauthorizedException,
  UseGuards,
} from '@nestjs/common'
import { User } from './user.entity'
import { UserService } from './user.service'
import { CreateUserDto } from './dto/create-user.dto'
import { ApiOAuth2, ApiTags, ApiOperation, ApiResponse, ApiBearerAuth, ApiHeader } from '@nestjs/swagger'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { AuthContext as IAuthContext } from '../common/interfaces/auth-context.interface'
import { UserDto } from './dto/user.dto'
import { SystemActionGuard } from '../auth/system-action.guard'
import { RequiredSystemRole } from '../common/decorators/required-role.decorator'
import { SystemRole } from './enums/system-role.enum'
import { TypedConfigService } from '../config/typed-config.service'
import axios from 'axios'
import { AccountProviderDto } from './dto/account-provider.dto'
import { ACCOUNT_PROVIDER_DISPLAY_NAME } from './constants/acount-provider-display-name.constant'
import { AccountProvider } from './enums/account-provider.enum'
import { CreateLinkedAccountDto } from './dto/create-linked-account.dto'
import { Audit, TypedRequest } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { Context } from '../common/context/context'
import { CustomHeaders } from '../common/constants/header.constants'
import { REFERRAL_REGISTRATION_ERRORS } from '../exceptions/referral-registration.exception'
import { STATUS_CODES } from 'node:http'
import { Request } from 'express'
import { requestActor } from '../common/decorators/user-context.decorator'

// Audit resolvers run before validation pipes; malformed input has no target identity.
function linkedAccountTargetId(provider: unknown, userId: unknown): string | null {
  return typeof provider === 'string' && provider.length > 0 && typeof userId === 'string' && userId.length > 0
    ? `${provider}|${userId}`
    : null
}

function ApiReferralErrors(status: HttpStatus, recovery: string) {
  const errors = Object.entries(REFERRAL_REGISTRATION_ERRORS).filter(([, details]) => details.status === status)
  const envelope = { statusCode: status, error: STATUS_CODES[status] }
  const examples = Object.fromEntries(
    errors.map(([code, { message }]) => [code, { value: { ...envelope, message, code } }]),
  )
  return ApiResponse({
    status,
    description: `${Object.keys(examples).join(', ')}. ${recovery}`,
    content: { 'application/json': { schema: { type: 'object' }, examples } },
  })
}

@ApiTags('users')
@Controller('users')
@UseGuards(CombinedAuthGuard, AuthenticatedRateLimitGuard, SystemActionGuard)
@ApiOAuth2(['openid', 'profile', 'email'])
@ApiBearerAuth()
export class UserController {
  private readonly logger = new Logger(UserController.name)

  constructor(
    private readonly userService: UserService,
    private readonly configService: TypedConfigService,
  ) {}

  @Get('/me')
  @ApiOperation({
    summary: 'Get authenticated user',
    operationId: 'getAuthenticatedUser',
  })
  @ApiHeader(CustomHeaders.REFERRAL_CODE)
  @ApiReferralErrors(HttpStatus.CONFLICT, 'Continue without the conflicting referral code.')
  @ApiReferralErrors(
    HttpStatus.UNPROCESSABLE_ENTITY,
    'Use a valid referral code and an eligible email, or continue without a code.',
  )
  @ApiReferralErrors(HttpStatus.SERVICE_UNAVAILABLE, 'Retry with the same referral code later.')
  @ApiResponse({
    status: 200,
    description: 'User details',
    type: UserDto,
  })
  async getAuthenticatedUser(@AuthContext() authContext: IAuthContext): Promise<UserDto> {
    const user = await this.userService.findOne(authContext.userId)
    if (!user) {
      throw new NotFoundException(`User with ID ${authContext.userId} not found`)
    }

    return UserDto.fromUser(user)
  }

  @Post()
  @ApiOperation({
    summary: 'Create user',
    operationId: 'createUser',
  })
  @RequiredSystemRole(SystemRole.ADMIN)
  @Audit({
    action: AuditAction.CREATE,
    targetType: AuditTarget.USER,
    targetIdFromResult: (result: User) => result?.id,
    requestMetadata: {
      body: (req: TypedRequest<CreateUserDto>) => ({
        id: req.body?.id,
        name: req.body?.name,
        email: req.body?.email,
        defaultOrganizationDefaultRegionId: req.body?.defaultOrganizationDefaultRegionId,
        personalOrganizationDefaultRegionId: req.body?.personalOrganizationDefaultRegionId,
        role: req.body?.role,
        emailVerified: req.body?.emailVerified,
      }),
    },
  })
  async create(@Body() createUserDto: CreateUserDto, @Req() req: Request): Promise<User> {
    return this.userService.create(createUserDto, Context.admin(requestActor(req)))
  }

  @Get()
  @ApiOperation({
    summary: 'List all users',
    operationId: 'listUsers',
  })
  @RequiredSystemRole(SystemRole.ADMIN)
  async findAll(): Promise<User[]> {
    return this.userService.findAll()
  }

  @Get('/account-providers')
  @ApiOperation({
    summary: 'Get available account providers',
    operationId: 'getAvailableAccountProviders',
  })
  @ApiResponse({
    status: 200,
    description: 'Available account providers',
    type: [AccountProviderDto],
  })
  async getAvailableAccountProviders(): Promise<AccountProviderDto[]> {
    if (!this.configService.get('oidc.managementApi.enabled')) {
      this.logger.warn('OIDC Management API is not enabled')
      throw new NotFoundException()
    }

    const token = await this.getManagementApiToken()

    try {
      const response = await axios.get<{ name: string }[]>(this.managementApiUrl('connections'), {
        headers: {
          Authorization: `Bearer ${token}`,
        },
      })

      const supportedProviders = new Set([AccountProvider.GOOGLE, AccountProvider.GITHUB])

      const result: AccountProviderDto[] = response.data
        .filter((connection) => supportedProviders.has(connection.name as AccountProvider))
        .map((connection) => ({
          name: connection.name,
          displayName: ACCOUNT_PROVIDER_DISPLAY_NAME[connection.name as AccountProvider],
        }))

      return result
    } catch (error) {
      this.logger.error('Failed to get available account providers', error?.message || String(error))
      throw new UnauthorizedException()
    }
  }

  @Post('/linked-accounts')
  @ApiOperation({
    summary: 'Link account',
    operationId: 'linkAccount',
  })
  @ApiResponse({
    status: 204,
    description: 'Account linked successfully',
  })
  @Audit({
    action: AuditAction.LINK_ACCOUNT,
    targetType: AuditTarget.USER,
    targetIdFromRequest: (req) => linkedAccountTargetId(req.body?.provider, req.body?.userId),
    requestMetadata: {
      body: (req: TypedRequest<CreateLinkedAccountDto>) => ({
        provider: req.body?.provider,
        userId: req.body?.userId,
      }),
    },
  })
  async linkAccount(
    @AuthContext() authContext: IAuthContext,
    @Body() createLinkedAccountDto: CreateLinkedAccountDto,
  ): Promise<void> {
    if (!this.configService.get('oidc.managementApi.enabled')) {
      this.logger.warn('OIDC Management API is not enabled')
      throw new NotFoundException()
    }

    const authenticatedUser = await this.userService.findOne(authContext.userId)
    if (!authenticatedUser.emailVerified) {
      throw new ForbiddenException('Please verify your email address')
    }

    const userToLinkId = `${createLinkedAccountDto.provider}|${createLinkedAccountDto.userId}`

    // Verify user doesn't already exist in our user table
    const userToLink = await this.userService.findOne(userToLinkId)
    if (userToLink) {
      throw new BadRequestException('This account is already associated with another user')
    }

    const token = await this.getManagementApiToken()

    // Verify account is eligible to be linked (must be reachable via OIDC Management API)
    try {
      await axios.get(this.managementApiUrl('users', userToLinkId), {
        headers: {
          Authorization: `Bearer ${token}`,
        },
      })
    } catch (error) {
      if (axios.isAxiosError(error) && error.response?.status === 404) {
        throw new BadRequestException('Account not found or already linked to another user')
      }
      throw error
    }

    // Link account
    try {
      await axios.post(
        this.managementApiUrl('users', authContext.userId, 'identities'),
        {
          provider: createLinkedAccountDto.provider,
          user_id: createLinkedAccountDto.userId,
        },
        {
          headers: {
            Authorization: `Bearer ${token}`,
          },
        },
      )
    } catch (error) {
      this.logger.error('Failed to link account', error?.message || String(error))
      throw new UnauthorizedException()
    }
  }

  @Delete('/linked-accounts/:provider/:providerUserId')
  @ApiOperation({
    summary: 'Unlink account',
    operationId: 'unlinkAccount',
  })
  @ApiResponse({
    status: 204,
    description: 'Account unlinked successfully',
  })
  @Audit({
    action: AuditAction.UNLINK_ACCOUNT,
    targetType: AuditTarget.USER,
    targetIdFromRequest: (req) => linkedAccountTargetId(req.params.provider, req.params.providerUserId),
    requestMetadata: {
      params: (req) => ({
        provider: req.params.provider,
        providerUserId: req.params.providerUserId,
      }),
    },
  })
  async unlinkAccount(
    @AuthContext() authContext: IAuthContext,
    @Param('provider') provider: string,
    @Param('providerUserId') providerUserId: string,
  ): Promise<void> {
    if (!this.configService.get('oidc.managementApi.enabled')) {
      this.logger.warn('OIDC Management API is not enabled')
      throw new NotFoundException()
    }

    const token = await this.getManagementApiToken()

    try {
      await axios.delete(this.managementApiUrl('users', authContext.userId, 'identities', provider, providerUserId), {
        headers: {
          Authorization: `Bearer ${token}`,
        },
      })
    } catch (error) {
      this.logger.error('Failed to unlink account', error?.message || String(error))
      throw new UnauthorizedException()
    }
  }

  @Get('/:id')
  @ApiOperation({
    summary: 'Get user by ID',
    operationId: 'getUser',
  })
  @ApiResponse({
    status: 200,
    description: 'User details',
    type: UserDto,
  })
  @RequiredSystemRole(SystemRole.ADMIN)
  async getUserById(@Param('id') id: string): Promise<UserDto> {
    const user = await this.userService.findOne(id)
    if (!user) {
      throw new NotFoundException(`User with ID ${id} not found`)
    }

    return UserDto.fromUser(user)
  }

  private async getManagementApiToken(): Promise<string> {
    try {
      const body = new URLSearchParams({
        grant_type: 'client_credentials',
        client_id: this.configService.getOrThrow('oidc.managementApi.clientId'),
        client_secret: this.configService.getOrThrow('oidc.managementApi.clientSecret'),
        audience: this.configService.getOrThrow('oidc.managementApi.audience'),
      })
      const tokenResponse = await axios.post(this.configService.getOrThrow('oidc.managementApi.tokenUrl'), body, {
        headers: {
          'Content-Type': 'application/x-www-form-urlencoded',
        },
        maxRedirects: 0,
      })
      return tokenResponse.data.access_token
    } catch (error) {
      this.logger.error('Failed to get OIDC Management API token', error?.message || String(error))
      throw new UnauthorizedException()
    }
  }

  private managementApiUrl(...pathSegments: string[]): string {
    const path = pathSegments.map(encodeURIComponent).join('/')
    return `${this.configService.getOrThrow('oidc.managementApi.baseUrl')}/${path}`
  }
}
