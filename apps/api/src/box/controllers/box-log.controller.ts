// SPDX-License-Identifier: AGPL-3.0-only
import { BadRequestException, Body, Controller, HttpCode, Post, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { In, Not } from 'typeorm'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { RunnerContextDecorator } from '../../common/decorators/runner-context.decorator'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { OrganizationService } from '../../organization/services/organization.service'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { BoxRepository } from '../repositories/box.repository'
import { isBoxId } from '../utils/box-id.util'

@ApiExcludeController()
@Controller()
export class BoxLogController {
  constructor(
    private readonly boxes: BoxRepository,
    private readonly organizations: OrganizationService,
  ) {}

  @Post('runners/me/box-log-owners')
  @HttpCode(200)
  @UseGuards(CombinedAuthGuard, RunnerAuthGuard)
  async owners(@RunnerContextDecorator() runner: RunnerContext, @Body() ids: unknown) {
    if (
      !runner.runnerId ||
      !Array.isArray(ids) ||
      ids.length < 1 ||
      ids.length > 128 ||
      !ids.every((id) => typeof id === 'string' && id.length <= 128)
    ) {
      throw new BadRequestException('Expected up to 128 Box IDs')
    }
    const publicIds = ids.filter(isBoxId)
    if (!publicIds.length) return {}

    const assigned = await this.boxes.find({
      select: { id: true, organizationId: true },
      where: {
        runnerId: runner.runnerId,
        id: In(publicIds),
        organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION),
      },
    })
    if (!assigned.length) return {}

    const orgIds = [...new Set(assigned.map((box) => box.organizationId))]
    const enabledOrgs = await this.organizations.findRuntimeLogsEnabledIds(orgIds)
    return Object.fromEntries(
      assigned
        .filter((box) => enabledOrgs.has(box.organizationId))
        .map((box) => [box.id, { organizationId: box.organizationId }]),
    )
  }
}
