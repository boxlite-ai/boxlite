// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, Injectable, Logger, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { randomUUID } from 'node:crypto'
import { buffer } from 'node:stream/consumers'
import tar from 'tar-stream'
import { DataSource } from 'typeorm'
import { AgentAccountsService, type Provider } from '../agent-accounts/agent-accounts.service'
import { AgentModelService } from '../agent-model/agent-model.service'
import { BoxService } from '../box/services/box.service'
import { Context } from '../common/context/context'
import { PlatformReason } from '../common/context/platform-reason.enum'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { TypedConfigService } from '../config/typed-config.service'
import { McpDispatcher } from '../mcp/mcp-dispatcher'
import { agentModels, openCodeProvider } from '../agent-accounts/key-providers'
import { type AgentKind, BOX_ENV, PROGRAMS, settingsFiles } from './agent-settings'
import { AgentTerminalsService } from './agent-terminals.service'
import {
  boxCommand,
  INSTALL_PROGRAM,
  INSTALL_TMUX,
  programArgs,
  TERMINAL_PROGRAMS,
  type TerminalAgent,
  terminalFiles,
} from './terminal-programs'

export type StartInput = { task: string; agent: AgentKind; account: Provider; model: string; repository?: string }
export type AgentStart = {
  id: string
  task: string
  agent: string
  phase: 'box' | 'install' | 'repository' | 'agent' | 'done'
  error?: string
  box_id?: string
  agent_id?: string
}

const IMAGE = 'ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0'
const HOME = '/home/boxlite'
const HEARTBEAT_MS = 15_000
const SILENT = '2 minutes'
const IDLE_SECONDS = 30 * 60
/** Counted from when the person closes the last terminal, so that long work can end unseen. */
const TERMINAL_IDLE_SECONDS = 8 * 60 * 60
/** Stands where other agents have their own ID. A Box has one terminal agent. */
export const TERMINAL_ID = 'terminal'
/** Box `b` is what failed start `s` left. Once its ID is known, a Box that got the freed name does not count. */
const LEFT_BEHIND = `s.error IS NOT NULL AND b."organizationId" = s.org_id AND b."desiredState" <> 'destroyed'
  AND CASE WHEN s.box_id IS NULL THEN b.name = s.box_name ELSE b.id = s.box_id END`

type Sleep = { auto_stop: number; auto_resume?: boolean }
/** A start whose Box exists. Paths begin at that Box. */
type Job = {
  boxId: string
  call: <T>(method: string, path: string, body?: object | Buffer) => Promise<T>
  /** Runs a script, and ends the start with `failure` when it does not work. */
  exec: (failure: string, script: string, args: string[], user?: string) => Promise<void>
  save: (changes: Partial<AgentStart>) => Promise<void>
}

/** What the person reads when a step fails. Anything else is logged, and they get a general sentence. */
class StartFailed extends Error {}
/** Another API instance has ended this start, so this one must not write any more. */
class TakenOver extends Error {}

/** Makes a Box with an agent at work in it, or leaves nothing behind. */
@Injectable()
export class AgentStartsService {
  private readonly logger = new Logger(AgentStartsService.name)

  constructor(
    private readonly db: DataSource,
    private readonly config: TypedConfigService,
    private readonly accounts: AgentAccountsService,
    private readonly models: AgentModelService,
    private readonly boxes: BoxService,
    private readonly dispatcher: McpDispatcher,
    private readonly terminals: AgentTerminalsService,
  ) {}

  async start(who: OrganizationAuthContext, input: StartInput): Promise<{ id: string }> {
    if (!this.config.get('agentAccounts.modelUrl'))
      throw new ServiceUnavailableException('Agents are not set up on this server yet.')
    const offered = agentModels(input.account, await this.accounts.models(who, input.account))
    if (!offered[input.agent]?.includes(input.model))
      throw new ConflictException('This model is no longer offered. Pick another one.')
    return this.begin(who, input, { auto_stop: IDLE_SECONDS }, (job) => this.setUp(who, input, job))
  }

  /** Opens a program that the person signs in to by themselves, in its own terminal. */
  async open(who: OrganizationAuthContext, agent: TerminalAgent): Promise<{ id: string }> {
    if (!this.config.get('agentAccounts.types')?.includes(agent))
      throw new ServiceUnavailableException('This agent is not available yet.')
    await this.terminals.requireOnlyMember(who)
    const { name } = TERMINAL_PROGRAMS[agent]
    // Waking ends in a new sign-in, so only the person does it.
    const sleep = { auto_stop: TERMINAL_IDLE_SECONDS, auto_resume: false }
    return this.begin(who, { task: name, agent }, sleep, async ({ boxId, call, exec, save }) => {
      // Somebody may have joined while the Box was made.
      await this.terminals.mark(who, boxId, agent).catch((error) => {
        throw error instanceof ConflictException ? new StartFailed(error.message) : error
      })
      await save({ phase: 'install' })
      const failure = `Could not install ${name}. Try again later.`
      // The program is large, and on a slow connection it takes more time than one command has.
      const install = (script: string, args: string[]) => {
        const attempt = () => exec(failure, script, args, 'root')
        return attempt().catch(attempt)
      }
      await Promise.all([install(INSTALL_TMUX, []), install(INSTALL_PROGRAM, programArgs(agent))])
      await call('PUT', `/files?path=${encodeURIComponent(HOME)}`, await pack(terminalFiles(agent)))
      return TERMINAL_ID
    })
  }

  private async begin(
    who: OrganizationAuthContext,
    { task, agent }: { task: string; agent: string },
    sleep: Sleep,
    work: (job: Job) => Promise<string>,
  ): Promise<{ id: string }> {
    const id = randomUUID()
    const worker = randomUUID()
    // The name is saved before the Box exists, so whoever cleans up can find it.
    const boxName = `agent-${id.replaceAll('-', '').slice(0, 12)}`
    await this.db.query(
      `INSERT INTO agent_start (id, org_id, user_id, task, agent, box_name, worker) VALUES ($1, $2, $3, $4, $5, $6, $7)`,
      [id, who.organizationId, who.userId, task, agent, boxName, worker],
    )
    void this.run(who, { id, worker, boxName, sleep }, work)
    return { id }
  }

  /** Only the person who started it can follow it. */
  async get(who: OrganizationAuthContext, id: string): Promise<AgentStart> {
    const [row] = await this.db.query(
      `SELECT id, task, agent, phase, error, box_id, agent_id FROM agent_start
       WHERE id = $1 AND org_id = $2 AND user_id = $3`,
      [id, who.organizationId, who.userId],
    )
    if (!row) throw new NotFoundException('This start is no longer known. Look for the agent in the list.')
    return Object.fromEntries(Object.entries(row).filter(([, value]) => value !== null)) as AgentStart
  }

  /**
   * Ends starts whose API instance went away, and deletes every Box a failed start still has. A Box
   * that a paused instance creates later is found too, because the row keeps its name for a day, and
   * for as long as its Box cannot be deleted.
   */
  @Cron(CronExpression.EVERY_30_SECONDS, { name: 'agent-starts-cleanup', waitForCompletion: true })
  async cleanUp(): Promise<void> {
    await this.db.query(
      `UPDATE agent_start SET error = 'The start was interrupted. Start the agent again.'
       WHERE phase <> 'done' AND error IS NULL AND seen_at < now() - $1::interval`,
      [SILENT],
    )
    const left = await this.db.query(`SELECT b.id, b."organizationId" FROM agent_start s JOIN box b ON ${LEFT_BEHIND}`)
    for (const box of left) await this.deleteBox(box.id, box.organizationId)
    await this.db.query(
      `DELETE FROM agent_start s WHERE created_at < now() - interval '1 day'
       AND NOT EXISTS (SELECT 1 FROM box b WHERE ${LEFT_BEHIND})`,
    )
  }

  private async run(
    who: OrganizationAuthContext,
    job: { id: string; worker: string; boxName: string; sleep: Sleep },
    work: (job: Job) => Promise<string>,
  ) {
    let boxId: string | undefined
    let phase: AgentStart['phase'] = 'box'
    const save = async (changes: Partial<AgentStart>) => {
      phase = changes.phase ?? phase
      const [, saved] = await this.db.query(
        `UPDATE agent_start SET phase = $3, box_id = COALESCE($4, box_id), agent_id = COALESCE($5, agent_id),
         error = $6, seen_at = now() WHERE id = $1 AND worker = $2 AND error IS NULL AND phase <> 'done'`,
        [job.id, job.worker, phase, changes.box_id ?? null, changes.agent_id ?? null, changes.error ?? null],
      )
      if (!saved) throw new TakenOver()
    }
    const heartbeat = setInterval(() => {
      this.db
        .query('UPDATE agent_start SET seen_at = now() WHERE id = $1 AND worker = $2', [job.id, job.worker])
        .catch(() => this.logger.warn(`Could not refresh start ${job.id}`))
    }, HEARTBEAT_MS)
    try {
      const box = await this.call<{ box_id: string }>(who, 'POST', '/boxes', {
        name: job.boxName,
        image: IMAGE,
        cpus: 1,
        memory_mib: 2048,
        disk_size_gb: 8,
        ...job.sleep,
        env: BOX_ENV,
        network: { outbound: { mode: 'enabled' } },
      })
      boxId = box.box_id
      await save({ box_id: boxId })
      const call: Job['call'] = (method, path, body) => this.call(who, method, `/boxes/${boxId}${path}`, body)
      const exec: Job['exec'] = async (failure, script, args, user) => {
        const out = await call<{ exit_code: number; stderr?: string }>('POST', '/exec', {
          ...boxCommand(script, args),
          ...(user && { user }),
          sync: true,
          timeout_seconds: 280,
        })
        if (out.exit_code === 0) return
        this.logger.warn(`Start ${job.id}: ${failure} ${String(out.stderr).slice(-300)}`)
        throw new StartFailed(failure)
      }
      const agentId = await work({ boxId, call, exec, save })
      await save({ phase: 'done', agent_id: agentId })
    } catch (error) {
      const known = error instanceof StartFailed
      this.logger.warn(`Start ${job.id} failed in ${phase}: ${error instanceof Error ? error.message : 'unknown'}`)
      const message = known ? error.message : 'Something went wrong. Start the agent again.'
      await save({ error: message }).catch(() => undefined)
      // Whatever is still there, such as a Box whose creation timed out, goes with the next clean-up.
      if (boxId) await this.deleteBox(boxId, who.organizationId)
    } finally {
      clearInterval(heartbeat)
    }
  }

  /** Gives OpenCode or Codex a key for the relay, the repository and the task. */
  private async setUp(who: OrganizationAuthContext, input: StartInput, { boxId, call, exec, save }: Job) {
    await save({ phase: 'install' })
    await exec('This Box did not get the agent program. Try again later.', 'test -x "$1"', [PROGRAMS[input.agent]])
    const cwd = input.repository ? `/workspace/${input.repository.split('/')[1]}` : '/workspace'
    const { api, fields } = await this.accounts.credential(who, input.account)
    const files = settingsFiles(input.agent, {
      key: await this.models.issueKey(who, boxId, input.account),
      url: this.config.getOrThrow('agentAccounts.modelUrl'),
      account: input.account,
      fields,
      model: modelId(input),
      api,
      cwd,
    })
    // Files, because command arguments end up in logs.
    await call('PUT', `/files?path=${encodeURIComponent(HOME)}`, await pack(files))

    if (input.repository) {
      await save({ phase: 'repository' })
      await exec(
        `Could not get ${input.repository}. Only public GitHub repositories work.`,
        'GIT_TERMINAL_PROMPT=0 git clone -q --depth 1 -- "$1" "$2"',
        [`https://github.com/${input.repository}.git`, cwd],
      )
    }

    await save({ phase: 'agent' })
    const agent = await call<{ id: string }>('POST', '/agents', {
      agent: input.agent,
      options: { cwd, config: { model: input.model } },
    })
    // The route that made the agent may add this row too, and either can be first.
    await this.db.query(
      `INSERT INTO console_agent (org_id, box_id, agent_id, provider, created_by, account_provider, repository)
       VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (org_id, box_id, agent_id)
       DO UPDATE SET account_provider = EXCLUDED.account_provider, repository = EXCLUDED.repository`,
      [who.organizationId, boxId, agent.id, input.agent, who.userId, input.account, input.repository ?? null],
    )
    const path = `/agents/${encodeURIComponent(agent.id)}`
    await call('PATCH', path, { title: titleOf(input.task) }).catch(() => undefined)
    await call('POST', `${path}/turns`, { text: input.task })
    return agent.id
  }

  /** The API's own route, as this person, so quotas, billing, permissions and audit apply as they do to them. */
  private async call<T>(who: OrganizationAuthContext, method: string, path: string, body?: object | Buffer) {
    const response = await this.dispatcher.request(who, method, `/api/v1/${who.organizationId}${path}`, body)
    if (response.status < 300) return response.json as T
    const { message, error } = (response.json ?? {}) as { message?: unknown; error?: { message?: unknown } }
    const reason = error?.message ?? message
    // A person can act on a refusal, such as a used-up quota. A server fault says nothing to them.
    if (response.status < 500 && typeof reason === 'string') throw new StartFailed(reason)
    throw new Error(`${method} ${path.split('?')[0]} answered ${response.status}`)
  }

  private async deleteBox(id: string, organizationId: string): Promise<void> {
    await this.boxes.destroy(id, organizationId, Context.platform(PlatformReason.AGENT_START), 'id').catch((error) => {
      if (!(error instanceof NotFoundException)) this.logger.warn(`Box ${id} of a failed start is not deleted yet`)
    })
  }
}

/** The provider's own name for the model. OpenCode puts the provider first. */
const modelId = ({ agent, account, model }: StartInput) =>
  agent === 'opencode' ? model.slice(openCodeProvider(account).length + 1) : model

function titleOf(task: string): string {
  const [line] = task.trim().split('\n')
  return line.length <= 80 ? line : `${line.slice(0, 80).replace(/\s+\S*$/, '')}…`
}

/** Only the owner can read the files and the folders made for them. */
async function pack(files: Record<string, string>): Promise<Buffer> {
  const archive = tar.pack()
  const owner = { uid: 1000, gid: 1000, uname: 'boxlite', gname: 'boxlite' }
  const folders = new Set(
    Object.keys(files).flatMap((file) =>
      file
        .split('/')
        .slice(0, -1)
        .map((_, i, parts) => parts.slice(0, i + 1).join('/')),
    ),
  )
  for (const name of folders) archive.entry({ name, type: 'directory', mode: 0o700, ...owner })
  for (const [name, text] of Object.entries(files)) archive.entry({ name, mode: 0o600, ...owner }, text)
  archive.finalize()
  return buffer(archive)
}
