import {
  Body,
  ConflictException,
  Controller,
  ForbiddenException,
  HttpCode,
  NotFoundException,
  Post,
  UnauthorizedException,
  UseGuards,
  UsePipes,
  ValidationPipe,
} from '@nestjs/common'
import { ApiBearerAuth, ApiOkResponse, ApiOperation, ApiProperty, ApiSchema, ApiTags } from '@nestjs/swagger'
import { InjectRepository } from '@nestjs/typeorm'
import { IsInt, IsNotEmpty, IsString, Min } from 'class-validator'
import { Repository } from 'typeorm'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { OrGuard } from '../../auth/or.guard'
import { OtelCollectorGuard } from '../../auth/otel-collector.guard'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { RequiredApiRole } from '../../common/decorators/required-role.decorator'
import { OtelConfigDto } from '../../organization/dto/otel-config.dto'
import { OrganizationService } from '../../organization/services/organization.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { Box } from '../entities/box.entity'
import { RunnerService } from '../services/runner.service'

const PREVIOUS_EPOCH_GRACE_MS = 60_000
const POST_DESTROY_TAIL_GRACE_MS = 5 * 60_000

@ApiSchema({ name: 'InternalRuntimeLogsAuthorizeRequest' })
export class InternalRuntimeLogsAuthorizeRequestDto {
  @ApiProperty({ description: 'Runner bearer token presented to the collector.' })
  @IsString()
  @IsNotEmpty()
  runnerToken: string

  @ApiProperty({ description: 'Target box identifier.' })
  @IsString()
  @IsNotEmpty()
  boxId: string

  @ApiProperty({ description: 'Boot epoch allocated by the control plane.' })
  @IsInt()
  @Min(1)
  epoch: number
}

@ApiSchema({ name: 'InternalRuntimeLogsAuthorizeResponse' })
export class InternalRuntimeLogsAuthorizeResponseDto {
  @ApiProperty()
  organizationId: string

  @ApiProperty()
  boxId: string

  @ApiProperty()
  runnerId: string

  @ApiProperty()
  epoch: number

  @ApiProperty()
  mainLogsEnabled: boolean

  @ApiProperty()
  execLogsEnabled: boolean

  @ApiProperty({ type: OtelConfigDto, nullable: true, required: false })
  otelConfig?: OtelConfigDto | null
}

@ApiTags('internal')
@ApiBearerAuth()
@Controller('internal/runtime-logs')
@RequiredApiRole([SystemRole.ADMIN, 'otel-collector'])
@UseGuards(CombinedAuthGuard, OrGuard([SystemActionGuard, OtelCollectorGuard]))
@UsePipes(new ValidationPipe({ transform: true, whitelist: true, forbidNonWhitelisted: true }))
export class InternalRuntimeLogsController {
  constructor(
    private readonly runnerService: RunnerService,
    @InjectRepository(Box)
    private readonly boxRepository: Repository<Box>,
    private readonly organizationService: OrganizationService,
  ) {}

  @Post('authorize')
  @HttpCode(200)
  @ApiOperation({
    operationId: 'internalAuthorizeRuntimeLogs',
    summary: 'Verify runner ownership, box boot epoch, and authoritative organization runtime log policy',
  })
  @ApiOkResponse({ type: InternalRuntimeLogsAuthorizeResponseDto })
  async authorize(
    @Body() body: InternalRuntimeLogsAuthorizeRequestDto,
  ): Promise<InternalRuntimeLogsAuthorizeResponseDto> {
    const runner = await this.runnerService.findByApiKey(body.runnerToken)
    if (!runner) {
      throw new UnauthorizedException('Invalid runner token')
    }

    const box = await this.boxRepository.findOne({
      where: { id: body.boxId },
      select: {
        id: true,
        organizationId: true,
        runnerId: true,
        lastLogRunnerId: true,
        logEpoch: true,
        updatedAt: true,
      },
      cache: false,
    })
    if (!box) {
      throw new NotFoundException('Box not found')
    }

    const nowMs = Date.now()
    const ageMs = box.updatedAt ? Math.max(0, nowMs - box.updatedAt.getTime()) : Number.POSITIVE_INFINITY
    const ownsActive = box.runnerId === runner.id
    const ownsTailGrace = !box.runnerId && box.lastLogRunnerId === runner.id && ageMs <= POST_DESTROY_TAIL_GRACE_MS
    if (!ownsActive && !ownsTailGrace) {
      throw new ForbiddenException('Runner does not own this box')
    }

    const currentEpoch = box.logEpoch ?? 0
    if (currentEpoch <= 0 || body.epoch > currentEpoch) {
      throw new ConflictException('Invalid runtime log epoch')
    }
    const isCurrentEpoch = body.epoch === currentEpoch
    const isGracePreviousEpoch =
      body.epoch === currentEpoch - 1 && box.lastLogRunnerId === runner.id && ageMs <= PREVIOUS_EPOCH_GRACE_MS
    if (!isCurrentEpoch && !isGracePreviousEpoch) {
      throw new ConflictException('Stale runtime log epoch')
    }

    const policy = await this.organizationService.readRuntimeLogsPolicy(box.organizationId)
    if (!policy.mainLogsEnabled && !policy.execLogsEnabled) {
      throw new ForbiddenException('Runtime logs are disabled for this organization')
    }

    const otelConfig = await this.organizationService.getOtelConfigByOrganizationId(box.organizationId)
    return {
      organizationId: box.organizationId,
      boxId: box.id,
      runnerId: runner.id,
      epoch: body.epoch,
      mainLogsEnabled: policy.mainLogsEnabled,
      execLogsEnabled: policy.execLogsEnabled,
      otelConfig,
    }
  }
}
