// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, Injectable, Logger } from '@nestjs/common'
import { DataSource } from 'typeorm'
import { BoxService } from '../box/services/box.service'
import { lockMembers, requireOnlyMember } from '../box/utils/terminal-agent'
import { Context } from '../common/context/context'
import { PlatformReason } from '../common/context/platform-reason.enum'
import { OnAsyncEvent } from '../common/decorators/on-async-event.decorator'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import type { OrganizationMemberJoiningEvent } from '../organization/events/organization-member-joining.event'
import type { TerminalAgent } from './terminal-programs'

type Person = { organizationId: string; userId: string }

/** Keeps the Boxes in which a person signed in to their own plan away from everybody else. */
@Injectable()
export class AgentTerminalsService {
  private readonly logger = new Logger(AgentTerminalsService.name)

  constructor(
    private readonly db: DataSource,
    private readonly boxes: BoxService,
  ) {}

  requireOnlyMember({ organizationId }: Person): Promise<void> {
    return this.db.transaction((manager) => requireOnlyMember(manager, organizationId))
  }

  /** Has to come before the program can run, because everything that protects a sign-in looks for this mark. */
  async mark({ organizationId, userId }: Person, boxId: string, program: TerminalAgent): Promise<void> {
    await this.db.transaction(async (manager) => {
      await requireOnlyMember(manager, organizationId)
      await manager.query('INSERT INTO agent_terminal (box_id, org_id, user_id, program) VALUES ($1, $2, $3, $4)', [
        boxId,
        organizationId,
        userId,
        program,
      ])
    })
  }

  /** Lets nobody in until each of these Boxes has stopped, and with it the memory that holds the sign-in. */
  @OnAsyncEvent({ event: OrganizationEvents.MEMBER_JOINING })
  async handleMemberJoining({ entityManager, organizationId }: OrganizationMemberJoiningEvent): Promise<void> {
    await lockMembers(entityManager, organizationId)
    const running: { id: string; name: string }[] = await entityManager.query(
      `SELECT b.id, b.name FROM agent_terminal t JOIN box b ON b.id = t.box_id WHERE t.org_id = $1
       AND (b.state NOT IN ('stopped', 'archived', 'destroyed') OR b."desiredState" = 'started') ORDER BY b.name`,
      [organizationId],
    )
    if (!running.length) return
    // Nothing waits for these: each needs a connection, and the transaction that ends with the answer below holds one.
    for (const { id } of running)
      void this.boxes
        .stop(id, organizationId, Context.platform(PlatformReason.MEMBER_JOINING), undefined, 'id')
        // It may be on its way already. One that cannot stop is named below.
        .catch((error) => this.logger.warn(`Box ${id} is not stopped for a new member yet: ${error.message}`))
    throw new ConflictException(
      `A personal agent is still being stopped in this organization (${running.map(({ name }) => name).join(', ')}). ` +
        'Try again in a minute. If this stays, ask the owner to delete that Box.',
    )
  }
}
