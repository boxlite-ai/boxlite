/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { program } from '../agent-model/box-models.service'
import {
  BadRequestException,
  BadGatewayException,
  Controller,
  Get,
  Injectable,
  Logger,
  NotFoundException,
  UseGuards,
} from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { DataSource } from 'typeorm'
import type { Request, Response } from 'express'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'

export function requireConsole() {
  if (process.env.AGENTS_CONSOLE_ENABLED !== 'true') throw new NotFoundException()
}

@Injectable()
export class AgentIndex {
  constructor(private readonly db: DataSource) {}

  // Capture only confirmed operations. Never retry guest work on an index error.
  observe(req: Request, res: Response, boxId: string) {
    if (process.env.AGENTS_CONSOLE_ENABLED !== 'true' || req.method !== 'POST') return
    const { organizationId, userId } = req.user as OrganizationAuthContext
    const { agentId } = req.params
    const route: string = req.route.path
    res.once('finish', () => {
      if (res.statusCode >= 300) return
      const location = String(res.getHeader('location') ?? '')
      const id = location.match(/(?:^|\/)([\w-]{1,160})$/)?.[1]
      let write: Promise<unknown> | undefined
      if (route.endsWith('/agents') && id && res.statusCode === 201) {
        write = this.db.query(
          `INSERT INTO console_agent(org_id,box_id,agent_id,provider,created_by)
          VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING`,
          [organizationId, boxId, id, program(id), userId],
        )
      } else if (route.endsWith('/turns') && id && res.statusCode === 201) {
        write = this.db.query(
          'UPDATE console_agent SET turn_id=$4,updated_at=now() WHERE org_id=$1 AND box_id=$2 AND agent_id=$3',
          [organizationId, boxId, agentId, id],
        )
      } else if (route.endsWith('/close')) {
        write = this.db.query('DELETE FROM console_agent WHERE org_id=$1 AND box_id=$2 AND agent_id=$3', [
          organizationId,
          boxId,
          agentId,
        ])
      }
      write?.catch(() => Logger.warn('Unable to update agent index', 'AgentIndex'))
    })
  }

  /**
   * The account is shown only to the person whose it is. `key_revoked` says that the agent can never use
   * an account again, even one that is connected again, so it has to be started again.
   */
  async list(org: string, userId: string) {
    const items = await this.db.query(
      `SELECT a.box_id, a.agent_id, a.title, a.provider, a.turn_id, a.updated_at,
      a.repository, CASE WHEN a.created_by=$2 THEN a.account_provider END AS account,
      a.account_provider IS NOT NULL AND NOT EXISTS (SELECT 1 FROM agent_model_key k WHERE k.box_id=a.box_id)
      AND NOT EXISTS (SELECT 1 FROM agent_key_grant g WHERE g.box_id=a.box_id) AS key_revoked,
      b.name AS box_name, b.state AS box_state FROM console_agent a JOIN box b
      ON b.id=a.box_id AND b."organizationId"=a.org_id WHERE a.org_id=$1
      AND b.state NOT IN ('destroyed','destroying')
      UNION ALL SELECT t.box_id, 'terminal', NULL, t.program, NULL, t.created_at, NULL, NULL, false, b.name, b.state
      FROM agent_terminal t JOIN box b ON b.id=t.box_id AND b."organizationId"=t.org_id WHERE t.org_id=$1
      AND b.state NOT IN ('destroyed','destroying')
      AND NOT EXISTS (SELECT 1 FROM console_agent a WHERE a.org_id=t.org_id AND a.box_id=t.box_id AND a.agent_id='terminal')
      AND NOT EXISTS (SELECT 1 FROM agent_start s WHERE s.box_id=t.box_id AND s.phase<>'done') ORDER BY updated_at DESC, box_id, agent_id`,
      [org, userId],
    )
    return { items }
  }

  async rename(org: string, box: string, agent: string, title: unknown, sync: (name: string) => Promise<void>) {
    if (typeof title !== 'string' || !title.trim() || title.length > 120)
      throw new BadRequestException('Use 1–120 characters')
    const [entry] = await this.db.query(
      'SELECT provider FROM console_agent WHERE org_id=$1 AND box_id=$2 AND agent_id=$3',
      [org, box, agent],
    )
    if (!entry) throw new NotFoundException()
    if (entry.provider === 'opencode') {
      try {
        await sync(title.trim())
      } catch {
        throw new BadGatewayException('Could not confirm the OpenCode title. Check the session and retry.')
      }
    }
    const rows = await this.db.query(
      `WITH changed AS (UPDATE console_agent SET title=$4
      WHERE org_id=$1 AND box_id=$2 AND agent_id=$3 RETURNING title) SELECT title FROM changed`,
      [org, box, agent, title.trim()],
    )
    if (!rows.length) throw new NotFoundException()
    return rows[0]
  }
}

@ApiExcludeController()
@Controller('v1/:prefix')
@UseGuards(CombinedAuthGuard, OrganizationResourceActionGuard)
@RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES])
export class AgentConsoleController {
  constructor(private readonly index: AgentIndex) {}

  @Get('agents')
  list(@AuthContext() auth: OrganizationAuthContext) {
    requireConsole()
    return this.index.list(auth.organizationId, auth.userId)
  }
}
