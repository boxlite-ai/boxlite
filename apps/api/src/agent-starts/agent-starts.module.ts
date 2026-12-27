// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { Module } from '@nestjs/common'
import { AuthModule } from '../auth/auth.module'
import { BoxModule } from '../box/box.module'
import { BoxliteRestModule } from '../boxlite-rest/boxlite-rest.module'
import { McpModule } from '../mcp/mcp.module'
import { OrganizationModule } from '../organization/organization.module'
import { AgentStartsController } from './agent-starts.controller'
import { AgentStartsService } from './agent-starts.service'
import { AgentTerminalsService } from './agent-terminals.service'

@Module({
  imports: [AuthModule, BoxModule, BoxliteRestModule, McpModule, OrganizationModule],
  controllers: [AgentStartsController],
  providers: [AgentStartsService, AgentTerminalsService],
})
export class AgentStartsModule {}
