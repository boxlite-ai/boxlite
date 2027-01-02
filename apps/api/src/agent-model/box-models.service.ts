// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BadRequestException, ConflictException, Injectable } from '@nestjs/common'
import { DataSource } from 'typeorm'
import { AgentAccountsService, type Provider } from '../agent-accounts/agent-accounts.service'
import { agentModels, openCodeProvider } from '../agent-accounts/key-providers'
import { TypedConfigService } from '../config/typed-config.service'

export type AgentModel = { id: string; name: string; reasoning_levels: string[] }

/**
 * Which models a Box's key pays for. An agent only knows the catalog of its program, which also names models that the
 * account does not offer.
 */
@Injectable()
export class BoxModels {
  constructor(
    private readonly db: DataSource,
    private readonly accounts: AgentAccountsService,
    private readonly config: TypedConfigService,
  ) {}

  /**
   * Refuses a message with a model that the Box's named key does not allow, before the agent switches to it.
   * `message` is `undefined` when the API did not read the body as JSON. The Runner reads one of any media type, so
   * the model in it is unknown here.
   */
  async check(boxId: string, agentId: string, message?: { options?: { model?: unknown } }): Promise<void> {
    const model = message?.options?.model
    if (message && typeof model !== 'string') return
    const only = await this.named(boxId, agentId)
    if (only && !message)
      throw new BadRequestException('Send the message as a JSON body with Content-Type application/json.')
    if (only && only !== model) throw new ConflictException(`The key of this agent only allows ${only}.`)
  }

  /** The models to offer an agent, in the order of its account. `undefined` when its Box has no key of ours. */
  async offered(boxId: string, agentId: string): Promise<string[] | undefined> {
    const only = await this.named(boxId, agentId)
    if (only) return [only]
    const [account] = await this.db.query(
      `SELECT a.provider, a.org_id AS "organizationId", a.user_id AS "userId"
       FROM agent_model_key k JOIN agent_account a ON a.id = k.account_id WHERE k.box_id = $1`,
      [boxId],
    )
    if (!account) return undefined
    const provider: Provider = account.provider
    const models = await this.accounts.models(account, provider)
    const { fields, chatgptAccount } = await this.accounts.credential(account, provider)
    const offered = agentModels(provider, models, fields, this.config.get('agentAccounts.pairs'), !!chatgptAccount)
    return offered[program(agentId)] ?? []
  }

  private async named(boxId: string, agentId: string): Promise<string | undefined> {
    const [grant] = await this.db.query(
      `SELECT g.model, k.provider, g.switched_at, g.fallback_model FROM agent_key_grant g JOIN agent_key k ON k.id = g.key_ids[g.position+1]
       WHERE g.box_id = $1`,
      [boxId],
    )
    if (!grant) return undefined
    if (grant.switched_at) return grant.fallback_model
    return program(agentId) !== 'opencode' ? grant.model : `${openCodeProvider(grant.provider)}/${grant.model}`
  }
}

export const program = (agentId: string) =>
  agentId.startsWith('claude_') ? 'claude' : agentId.startsWith('codex_') ? 'codex' : 'opencode'

/** What an agent reports, cut down to what its account offers. */
export function narrow(agentId: string, reported: AgentModel[], offered: string[]): AgentModel[] {
  const known = new Map(reported.map((model) => [model.id, model]))
  // Claude and Codex can run a model they do not list. OpenCode needs it in its settings, so an agent started earlier may lack it.
  const unlisted = (id: string) => (program(agentId) !== 'opencode' ? [{ id, name: id, reasoning_levels: [] }] : [])
  return offered.flatMap((id) => known.get(id) ?? unlisted(id))
}
