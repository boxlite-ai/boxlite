// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  BadRequestException,
  ConflictException,
  HttpException,
  Injectable,
  Logger,
  ServiceUnavailableException,
} from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { DataSource, type EntityManager } from 'typeorm'
import { OnAsyncEvent } from '../common/decorators/on-async-event.decorator'
import type { TransactionalEvent } from '../common/events/transactional.event'
import { SealingKeys } from '../common/utils/sealed'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationEvents } from '../organization/constants/organization-events.constant'
import type { OrganizationUserRemovedEvent } from '../organization/events/organization-user-removed.event'
import { UserEvents } from '../user/constants/user-events.constant'
import type { UserLinkedEvent } from '../user/events/user-linked.event'
import { checkedFields, keyModels } from './key-provider.client'
import {
  agentModels,
  type Fields,
  isKeyProvider,
  type KeyCredential,
  KEY_PROVIDERS,
  keyProvider,
  type KeyProviderId,
} from './key-providers'
import {
  type Client,
  CODEX_API,
  CODEX_CLIENT,
  CredentialRefused,
  type DeviceCode,
  FIRST_CLIENT_ID,
  type Identity,
  OPENAI_API,
  OpenAiClient,
  type SignInAttempt,
  type Tokens,
} from './openai.client'

export type Person = { organizationId: string; userId: string }
/** Accounts that are a key, and not a sign-in. */
export type KeyAccount = 'openai' | KeyProviderId
export type Provider = 'chatgpt' | KeyAccount
export const PROVIDERS: Provider[] = ['chatgpt', 'openai', ...(Object.keys(KEY_PROVIDERS) as KeyProviderId[])]
/** Listed so the page can say that they come later. */
const PLANNED = ['copilot', 'grok-build']
/** Plans that a person signs in to inside each agent. BoxLite never sees the sign-in. */
const IN_THE_BOX = ['claude', 'google', 'muse-plan']
export const isProvider = (value: string): value is Provider => PROVIDERS.includes(value as Provider)

/**
 * What a request to the provider needs. `api` is OpenAI's address, which its two accounts use. `chatgptAccount` is
 * there for a ChatGPT account from a one-time code, which only Codex can use.
 */
export type Credential = { api: string; token: string; fields?: Fields; chatgptAccount?: string }

export type AgentAccount = {
  provider: string
  /** `in_box` is a plan that the person signs in to inside each agent, so there is nothing to connect. */
  status: 'connected' | 'expired' | 'none' | 'in_box' | 'unavailable'
  /** Why an account that BoxLite offers cannot be used here. */
  message?: string
  /** Why the last one-time code did not connect this account. */
  sign_in_error?: string
  connected_at?: string
  expires_at?: string
  models: Record<string, string[]>
}

/** The person has to connect the account again before anything can use it. */
export class AccountNotConnected extends ConflictException {
  constructor() {
    super('This account is not connected. Connect it again in Agent accounts.')
  }
}

/** This server, or this organization, does not let the account be used now. Connecting it again would not help. */
export class AccountUnavailable extends ConflictException {
  constructor(message = 'This account is not available yet.') {
    super(message)
  }
}

/** Members share their Boxes, and OpenAI does not allow one person's plan to answer another person's requests. */
export class PlanNotShared extends AccountUnavailable {
  constructor() {
    super('A ChatGPT plan works only in an organization where you are the only member. Use an API key here.')
  }
}

type ChatGpt = Client & { subject: string; idToken: string; chatgptAccount?: string; access?: string; refresh?: string }
/** A one-time code that waits for the person or is being finished, or why the last one failed. */
type CodeAttempt = (DeviceCode & { nextPoll: number }) | { claimed: true } | { failed: string }
type Row = {
  id: string
  credential: string
  status: 'connected' | 'expired'
  connected_at: Date
  renew_at: Date | null
  expires_at: Date | null
}

const RENEW_EARLY_SECONDS = 5 * 60
const REFRESH_TOKEN_DAYS = 30
const MODELS_FRESH_MS = 5 * 60_000
const CODES_OFF = 'ChatGPT sign-in with a one-time code is turned off on this server.'

/** One person's own accounts in one organization. Their credentials never leave the server, except to the provider. */
@Injectable()
export class AgentAccountsService {
  private readonly logger = new Logger(AgentAccountsService.name)
  private readonly renewals = new Map<string, Promise<string>>()
  private readonly listed = new Map<string, { until: number; models: string[] }>()

  constructor(
    private readonly db: DataSource,
    private readonly config: TypedConfigService,
    private readonly openai: OpenAiClient,
  ) {}

  async list(who: Person, shared?: boolean): Promise<AgentAccount[]> {
    shared ??= await this.shared(who)
    const accounts = await Promise.all(
      PROVIDERS.map(async (provider): Promise<AgentAccount> => {
        const available = this.available(provider)
        if (!available && provider !== 'chatgpt') return { provider, status: 'unavailable', models: {} }
        const row = await this.find(this.db, who, provider)
        const plan = row && provider === 'chatgpt' ? this.open<ChatGpt>(who, provider, row) : undefined
        const codesOff = plan?.kind === 'codex' && !this.usesCodes()
        if (!available || codesOff || (shared && provider === 'chatgpt'))
          return {
            provider,
            status: 'unavailable',
            ...(codesOff ? { message: CODES_OFF } : available && { message: new PlanNotShared().message }),
            // A saved account can still be removed.
            ...(row && { connected_at: row.connected_at.toISOString() }),
            models: {},
          }
        const sign_in_error = provider === 'chatgpt' ? await this.codeError(who) : undefined
        if (!row) return { provider, status: 'none', ...(sign_in_error && { sign_in_error }), models: {} }
        let status = row.status
        let models: string[] = []
        if (status === 'connected')
          try {
            models = await this.models(who, provider)
          } catch (error) {
            // Without its models the account stays connected: the provider may only be slow.
            if (error instanceof AccountNotConnected) status = 'expired'
          }
        return {
          provider,
          status,
          connected_at: row.connected_at.toISOString(),
          ...(row.expires_at && { expires_at: row.expires_at.toISOString() }),
          ...(sign_in_error && { sign_in_error }),
          models: agentModels(
            provider,
            models,
            isKeyProvider(provider) ? this.open<KeyCredential>(who, provider, row)?.fields : undefined,
            this.config.get('agentAccounts.pairs'),
            plan?.kind === 'codex',
          ),
        }
      }),
    )
    const types = this.config.get('agentAccounts.types')
    const plans = IN_THE_BOX.map((provider): AgentAccount => {
      const offered = types?.includes(provider)
      if (shared && offered)
        return {
          provider,
          status: 'unavailable',
          models: {},
          message:
            'Members share Boxes. Use an API key here or switch to an organization where you are the only member.',
        }
      return { provider, status: offered ? 'in_box' : 'unavailable', models: {} }
    })
    // ChatGPT already has a separate account entry. Only show the CLI when it can open.
    if (!shared && types?.includes('codex-cli')) plans.push({ provider: 'codex-cli', status: 'in_box', models: {} })
    return [
      ...accounts,
      ...plans,
      ...PLANNED.map((provider): AgentAccount => ({ provider, status: 'unavailable', models: {} })),
    ]
  }

  async connectKey(who: Person, provider: KeyAccount, key: string, entered?: Fields): Promise<void> {
    this.requireAvailable(provider)
    const keyed = keyProvider(provider)
    const fields = keyed && checkedFields(keyed, entered)
    await this.askModels(provider, { token: key, fields }).catch((error) => {
      if (!(error instanceof CredentialRefused)) throw error
      throw new BadRequestException(`${keyed?.name ?? 'OpenAI'} did not accept this key.`)
    })
    await this.save(who, provider, { key, ...(fields && { fields }) }, null, null)
  }

  /** Where the person signs in. The answer comes back to {@link completeSignIn}. */
  async startSignIn(who: Person): Promise<string> {
    this.requireAvailable('chatgpt')
    await this.requireAllowed(who, 'chatgpt')
    // An expired account keeps its client ID, so OpenAI treats this as the same installation.
    const row = await this.find(this.db, who, 'chatgpt')
    const held = row && this.open<ChatGpt>(who, 'chatgpt', row)
    const known = held?.kind ? undefined : held
    const attempt: SignInAttempt = {
      clientId: this.config.get('agentAccounts.openaiClientId') ?? known?.clientId ?? FIRST_CLIENT_ID,
      redirectUri: this.config.getOrThrow('agentAccounts.openaiRedirectUri'),
      verifier: randomBytes(32).toString('base64url'),
      nonce: randomBytes(16).toString('base64url'),
    }
    // The organization is part of `state`, so the page that gets the answer knows where to send it.
    const state = `${who.organizationId}.${randomBytes(32).toString('base64url')}`
    await this.forgetOldAttempts()
    await this.db.query(
      `INSERT INTO agent_account_attempt (state_hash, org_id, user_id, attempt, expires_at)
       VALUES ($1, $2, $3, $4, now() + interval '15 minutes')`,
      [
        stateHash(state),
        who.organizationId,
        who.userId,
        this.keys().seal(JSON.stringify(attempt), this.binding(who, 'chatgpt')),
      ],
    )
    const [host] = await this.db.query('SELECT id FROM agent_account_host')
    return this.openai.signInUrl(attempt, state, `urn:uuid:${host.id}`, known?.idToken)
  }

  /** Works once, within 15 minutes, and only for the person who started it. */
  async completeSignIn(who: Person, answer: { code: string; state: string; clientId?: string }): Promise<void> {
    this.requireAvailable('chatgpt')
    await this.requireAllowed(who, 'chatgpt')
    const refused = () => new ConflictException('This sign-in did not work. Connect ChatGPT again.')
    const [rows] = await this.db.query(
      `DELETE FROM agent_account_attempt
       WHERE state_hash = $1 AND org_id = $2 AND user_id = $3 AND expires_at > now() RETURNING attempt`,
      [stateHash(answer.state), who.organizationId, who.userId],
    )
    if (!rows.length) throw refused()
    const attempt = JSON.parse(this.keys().unseal(rows[0].attempt, this.binding(who, 'chatgpt'))) as SignInAttempt
    if (attempt.clientId === FIRST_CLIENT_ID) {
      if (!answer.clientId || answer.clientId === FIRST_CLIENT_ID) throw refused()
      attempt.clientId = answer.clientId
    } else if (answer.clientId && answer.clientId !== attempt.clientId) throw refused()
    await this.connectPlan(who, { clientId: attempt.clientId }, () => this.openai.exchange(attempt, answer.code)).catch(
      (error) => {
        if (!(error instanceof CredentialRefused)) throw error
        throw refused()
      },
    )
  }

  /** Whether ChatGPT is connected with a one-time code here, and not with the browser flow. */
  usesCodes(): boolean {
    return !!this.config.get('agentAccounts.encryptionKeys') && !!this.config.get('agentAccounts.openaiDeviceSignIn')
  }

  /** A code for the person to enter at OpenAI. {@link finishCode} notices when they did. Replaces an earlier code. */
  async startCode(who: Person): Promise<{ url: string; code: string }> {
    if (!this.usesCodes()) throw new AccountUnavailable()
    await this.requireAllowed(who, 'chatgpt')
    await this.forgetOldAttempts()
    const device = await this.openai.deviceCode()
    const attempt = { ...device, nextPoll: Date.now() + device.intervalSeconds * 1000 }
    await this.db.query(
      `INSERT INTO agent_account_attempt (state_hash, org_id, user_id, attempt, expires_at)
       VALUES ($1, $2, $3, $4, now() + interval '15 minutes')
       ON CONFLICT (state_hash) DO UPDATE SET attempt = EXCLUDED.attempt, expires_at = EXCLUDED.expires_at`,
      [this.codeKey(who), who.organizationId, who.userId, this.sealCode(who, attempt)],
    )
    return { url: this.openai.devicePage, code: device.code }
  }

  /**
   * Connects ChatGPT if the person has approved their code, and answers whether it did. The page asks often, so this
   * asks OpenAI only when its interval has passed. It never throws: a failure waits in the list as `sign_in_error`.
   */
  async finishCode(who: Person): Promise<boolean> {
    if (!this.usesCodes()) return false
    let device: DeviceCode | undefined
    let claim: string | undefined
    try {
      if (await this.shared(who)) return false
      device = await this.takePoll(who)
      const approved = device && (await this.openai.deviceApproval(device))
      // Another instance may have seen the same approval, or the person may have asked for a new code meanwhile.
      if (!device || !approved) return false
      claim = await this.claimCode(who, device)
      if (!claim) return false
      await this.connectPlan(who, CODEX_CLIENT, () => this.openai.exchangeDevice(approved), claim)
      return true
    } catch (error) {
      if (!(error instanceof HttpException || error instanceof CredentialRefused))
        this.logger.error(`A one-time code sign-in failed: ${error}`)
      const message = error instanceof HttpException ? error.message : 'This sign-in did not work. Get a new code.'
      try {
        // Without the claim this code is no longer the person's, so its end is not news to them.
        claim ??= device && (await this.claimCode(who, device))
        if (claim) await this.failCode(who, claim, message)
      } catch (unsaved) {
        this.logger.error(`Could not keep why a one-time code failed: ${unsaved}`)
      }
      return false
    }
  }

  /** The code to ask OpenAI about now, if any. Moves the time of the next poll first, so other instances wait. */
  private takePoll(who: Person): Promise<DeviceCode | undefined> {
    return this.db.transaction(async (tx) => {
      const [row] = await tx.query(
        `SELECT attempt FROM agent_account_attempt
         WHERE state_hash = $1 AND expires_at > now() FOR UPDATE SKIP LOCKED`,
        [this.codeKey(who)],
      )
      const attempt = row && this.openCode(who, row.attempt)
      if (!attempt || !('deviceId' in attempt) || attempt.nextPoll > Date.now()) return undefined
      const nextPoll = Date.now() + attempt.intervalSeconds * 1000
      await tx.query('UPDATE agent_account_attempt SET attempt = $2 WHERE state_hash = $1', [
        this.codeKey(who),
        this.sealCode(who, { ...attempt, nextPoll }),
      ])
      return attempt
    })
  }

  /**
   * Marks the attempt as being finished, if it is still about this code. Only one caller gets the mark. A removal or
   * a newer code takes the mark away, and then the sign-in is not saved.
   */
  private claimCode(who: Person, { deviceId }: DeviceCode): Promise<string | undefined> {
    return this.db.transaction(async (tx) => {
      const [row] = await tx.query('SELECT attempt FROM agent_account_attempt WHERE state_hash = $1 FOR UPDATE', [
        this.codeKey(who),
      ])
      const attempt = row && this.openCode(who, row.attempt)
      if (!attempt || !('deviceId' in attempt) || attempt.deviceId !== deviceId) return undefined
      const claim = this.sealCode(who, { claimed: true })
      await tx.query('UPDATE agent_account_attempt SET attempt = $2 WHERE state_hash = $1', [this.codeKey(who), claim])
      return claim
    })
  }

  /** Keeps the reason for the page, unless the person has removed the account or has a newer code. */
  private async failCode(who: Person, claim: string, failed: string): Promise<void> {
    await this.db.query(
      `UPDATE agent_account_attempt SET attempt = $3, expires_at = now() + interval '15 minutes'
       WHERE state_hash = $1 AND attempt = $2`,
      [this.codeKey(who), claim, this.sealCode(who, { failed })],
    )
  }

  private async codeError(who: Person): Promise<string | undefined> {
    if (!this.usesCodes()) return undefined
    const [row] = await this.db.query(
      'SELECT attempt, expires_at <= now() AS late FROM agent_account_attempt WHERE state_hash = $1',
      [this.codeKey(who)],
    )
    const attempt = row && this.openCode(who, row.attempt)
    if (attempt && 'failed' in attempt) return attempt.failed
    return row?.late ? 'This code ran out. Get a new one.' : undefined
  }

  /** One row per person. The space keeps it apart from every `state`, which has none. */
  private codeKey(who: Person): string {
    return stateHash(`one-time code ${JSON.stringify([who.organizationId, who.userId])}`)
  }
  private sealCode(who: Person, attempt: CodeAttempt): string {
    return this.keys().seal(JSON.stringify(attempt), this.binding(who, 'chatgpt', 'codex'))
  }
  private openCode(who: Person, sealed: string): CodeAttempt | undefined {
    try {
      return JSON.parse(this.keys().unseal(sealed, this.binding(who, 'chatgpt', 'codex')))
    } catch {
      return undefined
    }
  }

  /** Keeps those that just ran out, so that the page can say so. */
  private async forgetOldAttempts(): Promise<void> {
    await this.db.query(`DELETE FROM agent_account_attempt WHERE expires_at <= now() - interval '1 hour'`)
  }

  /** Saves what `exchange` gets from OpenAI. From then on every way out that does not save the session ends it. */
  private async connectPlan(
    who: Person,
    client: Client,
    exchange: () => Promise<Tokens & Identity & { chatgptAccount?: string }>,
    claim?: string,
  ): Promise<void> {
    let session: string | undefined
    try {
      const { access, refresh, idToken, subject, chatgptAccount, expiresIn } = await exchange()
      session = refresh
      const row = await this.find(this.db, who, 'chatgpt')
      const current = row && this.open<ChatGpt>(who, 'chatgpt', row)
      if (current && current.subject !== subject)
        throw new ConflictException('This is a different ChatGPT account. Remove the current one first.')
      const credential = { ...client, subject, idToken, ...(chatgptAccount && { chatgptAccount }), access, refresh }
      await this.save(who, 'chatgpt', credential, expiresIn, sessionDays(client), claim)
    } catch (error) {
      if (error instanceof CredentialRefused) {
        session = error.issued
        this.logger.warn(`ChatGPT sign-in refused: ${error.message}`)
      }
      if (session) await this.openai.revoke(client, session)
      throw error
    }
  }

  /** Asks the provider now, so a wrong or withdrawn credential shows. */
  async test(who: Person, provider: Provider): Promise<void> {
    this.requireAvailable(provider)
    await this.models(who, provider, true)
  }

  /** Deletes the account. Answers whether the provider confirmed that it ended the session too. */
  async remove(who: Person, provider: Provider): Promise<boolean> {
    const [rows] = await this.db.transaction(async (tx) => {
      // First, so that a one-time code being finished now is either saved already or not saved at all.
      if (provider === 'chatgpt')
        await tx.query('DELETE FROM agent_account_attempt WHERE state_hash = $1', [this.codeKey(who)])
      return tx.query('DELETE FROM agent_account WHERE org_id = $1 AND user_id = $2 AND provider = $3 RETURNING *', [
        who.organizationId,
        who.userId,
        provider,
      ])
    })
    return rows.length ? this.endSession(who, provider, rows[0]) : true
  }

  @OnAsyncEvent({ event: OrganizationEvents.USER_REMOVED })
  async handleUserRemoved(event: OrganizationUserRemovedEvent): Promise<void> {
    const people = [event.organizationId, event.userId]
    // The membership may still be there. The lock makes a sign-in that ends now wait, and then find it gone.
    await event.entityManager.query(
      'SELECT 1 FROM organization_user WHERE "organizationId" = $1 AND "userId" = $2 FOR UPDATE',
      people,
    )
    await this.forget(event, 'org_id = $1 AND user_id = $2', people)
  }

  /** The memberships have moved by now, so a sign-in that ends meanwhile is not saved. */
  @OnAsyncEvent({ event: UserEvents.LINKED })
  async handleUserLinked(event: UserLinkedEvent): Promise<void> {
    await this.forget(event, 'user_id = $1', [event.userId])
  }

  /** Deletes accounts with the caller's transaction, and ends their sessions once it is committed. */
  private async forget(event: TransactionalEvent, where: string, values: string[]): Promise<void> {
    await event.entityManager.query(`DELETE FROM agent_account_attempt WHERE ${where}`, values)
    const [rows] = await event.entityManager.query(`DELETE FROM agent_account WHERE ${where} RETURNING *`, values)
    event.afterCommit(async () => {
      for (const row of rows)
        await this.endSession({ organizationId: row.org_id, userId: row.user_id }, row.provider, row)
    })
  }

  /** Seals again with the first key what an older one sealed, so that the older one can leave the list. */
  @Cron(CronExpression.EVERY_HOUR, { name: 'agent-accounts-reseal', waitForCompletion: true })
  async reseal(): Promise<void> {
    if (!this.config.get('agentAccounts.encryptionKeys')) return
    const rows = await this.db.query(
      'SELECT id, org_id, user_id, provider, credential FROM agent_account WHERE NOT starts_with(credential, $1)',
      [this.keys().prefix],
    )
    let unreadable = 0
    for (const row of rows) {
      const who = { organizationId: row.org_id, userId: row.user_id }
      const held = this.open(who, row.provider, row)
      if (!held) unreadable++
      // A renewal or a new sign-in may have replaced it meanwhile. That one is sealed already.
      else
        await this.db.query(
          `UPDATE agent_account SET credential = $5
           WHERE org_id = $1 AND user_id = $2 AND provider = $3 AND credential = $4`,
          [row.org_id, row.user_id, row.provider, row.credential, this.close(who, row.provider, row.id, held)],
        )
    }
    if (rows.length)
      this.logger.log(`Sealed ${rows.length - unreadable} accounts with the first key; no key opens ${unreadable}`)
  }

  /**
   * What a request to the provider needs. Every use of an account comes through here. After the provider
   * answers 401, pass the token it `refused` to get a newer one. Do so only for a request that BoxLite
   * wrote; for any other, `test` the account.
   */
  async credential(who: Person, provider: Provider, refused?: string): Promise<Credential> {
    this.requireAvailable(provider)
    await this.requireAllowed(who, provider)
    const row = await this.find(this.db, who, provider)
    if (row?.status !== 'connected') throw new AccountNotConnected()
    const api = this.api(provider)
    const held = this.open(who, provider, row)
    if (!held) throw new AccountNotConnected()
    if ('key' in held) {
      if (held.key !== refused) return { api, token: held.key, fields: held.fields }
      await this.expire(this.db, who, provider, row, held)
      throw new AccountNotConnected()
    }
    if (held.kind === 'codex' && !this.usesCodes()) throw new AccountUnavailable(CODES_OFF)
    const used = held.kind === 'codex' ? { api: this.codexApi(), chatgptAccount: held.chatgptAccount } : { api }
    if (held.access && held.access !== refused && !isDue(row)) return { ...used, token: held.access }
    // One exchange, and one database connection, however many requests wait for it here.
    const id = this.binding(who, provider)
    let renewal = this.renewals.get(id)
    if (!renewal) {
      renewal = this.renew(who, provider, refused).finally(() => this.renewals.delete(id))
      this.renewals.set(id, renewal)
    }
    return { ...used, token: await renewal }
  }

  async models(who: Person, provider: Provider, fresh = false): Promise<string[]> {
    const id = this.binding(who, provider)
    const used = await this.credential(who, provider)
    const kept = this.listed.get(id)
    if (!fresh && kept && kept.until > Date.now()) return kept.models
    const models = await this.askModels(provider, used).catch(async (error) => {
      if (!(error instanceof CredentialRefused)) throw error
      this.listed.delete(id)
      const renewed = await this.credential(who, provider, used.token)
      return this.askModels(provider, renewed).catch(async (again) => {
        if (!(again instanceof CredentialRefused)) throw again
        await this.giveUp(who, provider, renewed.token)
        throw new AccountNotConnected()
      })
    })
    for (const [key, { until }] of this.listed) if (until <= Date.now()) this.listed.delete(key)
    this.listed.set(id, { until: Date.now() + MODELS_FRESH_MS, models })
    return models
  }

  async forAgent(who: Person, provider: Provider, agent: string, model: string) {
    const models = await this.models(who, provider)
    const credential = await this.credential(who, provider)
    const offered = agentModels(
      provider,
      models,
      credential.fields,
      this.config.get('agentAccounts.pairs'),
      !!credential.chatgptAccount,
    )
    if (!offered[agent]?.includes(model))
      throw new ConflictException('This model is no longer offered. Pick another one.')
    return credential
  }

  /** For a token that the provider refuses even though it is new. Renewing it again would change nothing. */
  async giveUp(who: Person, provider: Provider, token: string): Promise<void> {
    const row = await this.find(this.db, who, provider)
    const held = row && this.open(who, provider, row)
    if (!held || ('key' in held ? held.key : held.access) !== token) return
    if (await this.expire(this.db, who, provider, row, held)) await this.endSession(who, provider, row)
  }

  /** The row stays locked during the exchange, because a refresh token works once. */
  private async renew(who: Person, provider: Provider, refused?: string): Promise<string> {
    // What OpenAI issued and no committed row holds yet.
    let unsaved: { client: Client; refresh: string } | undefined
    const token = await this.db
      .transaction(async (tx) => {
        await tx.query("SET LOCAL lock_timeout = '12s'")
        const row = await this.find(tx, who, provider, true)
        if (row?.status !== 'connected') return null
        const held = this.open<ChatGpt>(who, provider, row)
        if (!held) return null
        // Another API instance renewed it while this one waited.
        if (held.access && held.access !== refused && !isDue(row)) return held.access
        try {
          const tokens = await this.openai.refresh(held, held.refresh ?? '')
          // Without a new refresh token the saved row still holds this session.
          if (tokens.refresh !== held.refresh) unsaved = { client: held, refresh: tokens.refresh }
          const next = {
            ...held,
            access: tokens.access,
            refresh: tokens.refresh,
            idToken: tokens.idToken ?? held.idToken,
          }
          await tx.query(
            `UPDATE agent_account SET credential = $4, renew_at = now() + $5 * interval '1 second',
             expires_at = now() + $6 * interval '1 day' WHERE org_id = $1 AND user_id = $2 AND provider = $3`,
            [
              who.organizationId,
              who.userId,
              provider,
              this.close(who, provider, row.id, next),
              tokens.expiresIn - RENEW_EARLY_SECONDS,
              sessionDays(held),
            ],
          )
          return tokens.access
        } catch (error) {
          if (!(error instanceof CredentialRefused)) throw error
          if (error.issued) unsaved = { client: held, refresh: error.issued }
          this.logger.warn(`Renewing a ${provider} account failed: ${error.message}`)
          await this.expire(tx, who, provider, row, held)
          return null
        }
      })
      .catch(async (error) => {
        if (unsaved) await this.openai.revoke(unsaved.client, unsaved.refresh)
        if (error?.code === '55P03') throw new ServiceUnavailableException('The account is being renewed. Try again.')
        throw error
      })
    if (token) return token
    if (unsaved) await this.openai.revoke(unsaved.client, unsaved.refresh)
    throw new AccountNotConnected()
  }

  private async find(
    db: DataSource | EntityManager,
    who: Person,
    provider: Provider,
    lock = false,
  ): Promise<Row | undefined> {
    const [row] = await db.query(
      `SELECT * FROM agent_account WHERE org_id = $1 AND user_id = $2 AND provider = $3${lock ? ' FOR UPDATE' : ''}`,
      [who.organizationId, who.userId, provider],
    )
    return row
  }

  /** Saves only for a member. Its lock on the membership makes a removal that runs meanwhile end first, or wait. */
  private async save(
    who: Person,
    provider: Provider,
    credential: ChatGpt | KeyCredential,
    expiresIn: number | null,
    days: number | null,
    claim?: string,
  ) {
    this.listed.delete(this.binding(who, provider))
    const id = randomUUID()
    await this.db.transaction(async (tx) => {
      if (claim) {
        // The same lock order as when a member is removed: membership, attempt, account.
        await tx.query('SELECT 1 FROM organization_user WHERE "organizationId" = $1 AND "userId" = $2 FOR KEY SHARE', [
          who.organizationId,
          who.userId,
        ])
        const [, held] = await tx.query('DELETE FROM agent_account_attempt WHERE state_hash = $1 AND attempt = $2', [
          this.codeKey(who),
          claim,
        ])
        if (!held) throw new ConflictException('This sign-in was replaced or removed. Get a new code.')
      }
      const [saved] = await tx.query(
        `INSERT INTO agent_account (id, org_id, user_id, provider, credential, status, renew_at, expires_at)
       SELECT $7, "organizationId", "userId", $3, $4, 'connected', now() + $5 * interval '1 second',
         now() + $6 * interval '1 day'
       FROM organization_user WHERE "organizationId" = $1 AND "userId" = $2 FOR KEY SHARE
       ON CONFLICT (org_id, user_id, provider) DO UPDATE SET status = 'connected',
       connected_at = now(), renew_at = EXCLUDED.renew_at, expires_at = EXCLUDED.expires_at RETURNING id`,
        [
          who.organizationId,
          who.userId,
          provider,
          this.close(who, provider, id, credential),
          expiresIn === null ? null : expiresIn - RENEW_EARLY_SECONDS,
          days,
          id,
        ],
      )
      if (!saved) throw new ConflictException('You are not a member of this organization any more.')
      // A reconnect keeps the ID that running Boxes reference. The upsert holds its lock until commit.
      if (saved.id !== id)
        await tx.query('UPDATE agent_account SET credential = $2 WHERE id = $1', [
          saved.id,
          this.close(who, provider, saved.id, credential),
        ])
    })
  }

  /** Forgets what no longer works, and answers whether it did. A new credential may have replaced it meanwhile. */
  private async expire(
    db: DataSource | EntityManager,
    who: Person,
    provider: Provider,
    row: Row,
    held: ChatGpt | KeyCredential,
  ): Promise<boolean> {
    const rest = 'key' in held ? { key: '' } : { ...held, access: undefined, refresh: undefined }
    const [, changed] = await db.query(
      `UPDATE agent_account SET status = 'expired', credential = $5, renew_at = NULL, expires_at = NULL
       WHERE org_id = $1 AND user_id = $2 AND provider = $3 AND credential = $4`,
      [who.organizationId, who.userId, provider, row.credential, this.close(who, provider, row.id, rest)],
    )
    return changed > 0
  }

  private async endSession(who: Person, provider: Provider, row: Row): Promise<boolean> {
    this.listed.delete(this.binding(who, provider))
    const held = this.open(who, provider, row)
    if (!held) return false
    if ('key' in held || !held.refresh) return true
    return this.openai.revoke(held, held.refresh)
  }

  private askModels(
    provider: Provider,
    { api = this.api(provider), token, fields, chatgptAccount }: Omit<Credential, 'api'> & { api?: string },
  ): Promise<string[]> {
    const keyed = keyProvider(provider)
    return keyed ? keyModels(keyed, { key: token, fields }) : this.openai.models(api, token, chatgptAccount)
  }

  private codexApi(): string {
    return CODEX_API
  }

  /** Where OpenAI's own accounts are used. {@link KEY_PROVIDERS} names the address of any other. */
  private api(provider: Provider): string {
    // A ChatGPT token goes to OpenAI only, whatever server the operator chose for API keys.
    return provider === 'chatgpt' ? OPENAI_API : (this.config.get('agentAccounts.openaiApiUrl') ?? OPENAI_API)
  }

  private available(provider: Provider): boolean {
    if (!this.config.get('agentAccounts.encryptionKeys')) return false
    if (isKeyProvider(provider)) return this.config.get('agentAccounts.types')?.includes(provider) ?? false
    if (provider === 'openai' || this.usesCodes()) return true
    const redirect = this.config.get('agentAccounts.openaiRedirectUri')
    if (!redirect) return false
    // OpenAI lets an installation register itself only when the answer returns to the same computer.
    return !!this.config.get('agentAccounts.openaiClientId') || redirect.startsWith('http://127.0.0.1:')
  }

  private requireAvailable(provider: Provider) {
    if (!this.available(provider)) throw new AccountUnavailable()
  }

  /** Asked each time, because someone may join after the plan was connected. */
  async shared(who: Person): Promise<boolean> {
    const others = await this.db.query(
      'SELECT 1 FROM organization_user WHERE "organizationId" = $1 AND "userId" <> $2 LIMIT 1',
      [who.organizationId, who.userId],
    )
    return !!others.length
  }

  private async requireAllowed(who: Person, provider: Provider): Promise<void> {
    if (provider === 'chatgpt' && (await this.shared(who))) throw new PlanNotShared()
  }

  private keys(): SealingKeys {
    return new SealingKeys(this.config.get('agentAccounts.encryptionKeys'), 'AGENT_ACCOUNT_ENCRYPTION_KEYS')
  }
  /**
   * What an account's encryption is tied to. An API from before {@link KEY_PROVIDERS} sends every account it can
   * decrypt to OpenAI, so after a rollback the extra word keeps it from reading another provider's key. One from
   * before one-time codes would use their tokens with the wrong address, so `codex` adds a word too.
   */
  private binding(who: Person, provider: Provider, kind?: Client['kind']): string {
    const own = provider in KEY_PROVIDERS ? ['own provider'] : kind ? [kind] : []
    return JSON.stringify([who.organizationId, who.userId, provider, ...own])
  }
  private close(who: Person, provider: Provider, id: string, value: ChatGpt | KeyCredential): string {
    // Older readers understand the same credential fields under the same outer binding.
    const binding = this.binding(who, provider, 'kind' in value ? value.kind : undefined)
    return this.keys().seal(JSON.stringify({ ...value, scope: 'personal', accountId: id }), binding)
  }
  /** Nothing when its key is not in the list, so the person connects again. */
  private open<T extends ChatGpt | KeyCredential>(who: Person, provider: Provider, row: Row): T | null {
    for (const kind of provider === 'chatgpt' ? ([undefined, 'codex'] as const) : [undefined])
      try {
        const sealed = this.keys().unseal(row.credential, this.binding(who, provider, kind))
        const { scope, accountId, ...value } = JSON.parse(sealed)
        if ((scope !== undefined || accountId !== undefined) && (scope !== 'personal' || accountId !== row.id))
          return null
        return value
      } catch {
        // Sealed for the other kind of sign-in, or with a key that is not in the list.
      }
    return null
  }
}

/** How long OpenAI's browser flow lasts. Nobody says how long a one-time code sign-in does. */
const sessionDays = ({ kind }: Client) => (kind ? null : REFRESH_TOKEN_DAYS)
const isDue = (row: Row) => !!row.renew_at && row.renew_at.getTime() <= Date.now()
const stateHash = (state: string) => createHash('sha256').update(state).digest('hex')
