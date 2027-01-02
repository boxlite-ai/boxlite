// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, Injectable, ServiceUnavailableException } from '@nestjs/common'
import { createRemoteJWKSet, decodeJwt, jwtVerify } from 'jose'
import { createHash } from 'node:crypto'

/** OpenAI refused the credential, or its replacement was lost. Asking again with it cannot help. */
export class CredentialRefused extends Error {
  /** `issued` is a refresh token that came with the refusal. Its session is still open at OpenAI. */
  constructor(
    message: string,
    readonly issued?: string,
  ) {
    super(message)
  }
}

export type Tokens = { access: string; refresh: string; idToken?: string; expiresIn: number }
export type Identity = { idToken: string; subject: string }
export type SignInAttempt = { clientId: string; redirectUri: string; verifier: string; nonce: string }
/** Who renews and ends a session. `codex` is a one-time code sign-in; without it, OpenAI's browser flow. */
export type Client = { clientId: string; kind?: 'codex' }
export type DeviceCode = { deviceId: string; code: string; intervalSeconds: number }

export const OPENAI_API = 'https://api.openai.com/v1'
/** Where the tokens of a one-time code sign-in work. */
export const CODEX_API = 'https://chatgpt.com/backend-api/codex'
/** Codex's own public client, the only one that OpenAI gives one-time codes. */
export const CODEX_CLIENT: Client = { clientId: 'app_EMoamEEZ73f0CkXaXp7hrann', kind: 'codex' }
/** The Codex in our Boxes, because the list of models depends on it. */
export const CODEX_VERSION = '0.177.4'
/** What a new installation sends before OpenAI has issued it a client ID. */
export const FIRST_CLIENT_ID = 'dynamic_agent_client'
const OAUTH = { browser: '/api/accounts/oauth', codex: '/oauth' }
const PLAN_USE = 'chatgpt.tokens.use.direct'
const SCOPE = `openid profile email offline_access resource.invoke ${PLAN_USE}`

// The request never left, so the refresh token is still unused.
const NOT_SENT = ['ECONNREFUSED', 'ENOTFOUND', 'EAI_AGAIN', 'ENETUNREACH', 'EHOSTUNREACH', 'UND_ERR_CONNECT_TIMEOUT']

// A key lists every model OpenAI has. Agents need the ones that write code and call tools.
const CHAT_MODEL = /^(gpt-[5-9]|o[3-9]|codex)/
const OTHER_USE =
  /audio|realtime|transcribe|tts|image|search|embedding|moderation|instruct|chat-latest|-\d{4}-\d{2}-\d{2}$/

// What Codex treats as the end of a session. Any other refusal, such as Cloudflare's 403, may pass.
const SESSION_ENDED = ['invalid_grant', 'refresh_token_expired', 'refresh_token_reused', 'refresh_token_invalidated']

/** One request to OpenAI. `chatgptAccount` is there for an account from a one-time code. */
export const openAiRequest = (api: string, path: string, token: string, chatgptAccount?: string) => ({
  url: api + path + (chatgptAccount && path === '/models' ? `?client_version=${CODEX_VERSION}` : ''),
  headers: { authorization: `Bearer ${token}`, ...(chatgptAccount && { 'chatgpt-account-id': chatgptAccount }) },
})

/**
 * "Sign in with ChatGPT" and the two API routes agents need.
 * https://developers.openai.com/siwc/token-sharing-open-source/sign-in
 * One-time codes follow Codex's own client instead:
 * https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/login/src/device_code_auth.rs
 */
@Injectable()
export class OpenAiClient {
  readonly auth: string = 'https://auth.openai.com'
  private keys?: ReturnType<typeof createRemoteJWKSet>

  signInUrl(attempt: SignInAttempt, state: string, hostId: string, idTokenHint?: string): string {
    const url = new URL(this.auth + '/api/accounts/authorize')
    url.search = new URLSearchParams({
      client_id: attempt.clientId,
      ...(attempt.clientId === FIRST_CLIENT_ID && { agent_name_hint: 'BoxLite' }),
      ...(idTokenHint && { id_token_hint: idTokenHint }),
      ext_agent_host_id: hostId,
      response_type: 'code',
      redirect_uri: attempt.redirectUri,
      scope: SCOPE,
      resource: OPENAI_API,
      state,
      nonce: attempt.nonce,
      code_challenge_method: 'S256',
      code_challenge: createHash('sha256').update(attempt.verifier).digest('base64url'),
    }).toString()
    return url.href
  }

  /** Trades the code for tokens, and proves whose they are. */
  async exchange(attempt: SignInAttempt, code: string): Promise<Tokens & Identity> {
    const tokens = await this.token(attempt, {
      grant_type: 'authorization_code',
      code,
      code_verifier: attempt.verifier,
      redirect_uri: attempt.redirectUri,
    })
    const { payload, ...identity } = await this.identify(attempt.clientId, tokens)
    if (payload.nonce !== attempt.nonce) throw new CredentialRefused('ID token from another sign-in', tokens.refresh)
    return { ...tokens, ...identity }
  }

  /** A code that the person enters at {@link devicePage}. */
  async deviceCode(): Promise<DeviceCode> {
    const response = await this.device('usercode', { client_id: CODEX_CLIENT.clientId }).catch(() => undefined)
    const body = response?.ok ? await response.json().catch(() => null) : null
    const { device_auth_id: deviceId, user_code, usercode, interval } = body ?? {}
    const code = user_code ?? usercode
    if (typeof deviceId !== 'string' || typeof code !== 'string')
      throw new ServiceUnavailableException('ChatGPT did not give a sign-in code. Try again.')
    return { deviceId, code, intervalSeconds: Math.max(Number(interval) || 5, 1) }
  }

  get devicePage(): string {
    return this.auth + '/codex/device'
  }

  /** What to exchange once the person has approved the code, and nothing before that. */
  async deviceApproval({ deviceId, code }: DeviceCode): Promise<{ code: string; verifier: string } | undefined> {
    const response = await this.device('token', { device_auth_id: deviceId, user_code: code }).catch(() => undefined)
    // OpenAI answers 403 or 404 until then. Without a clear answer the next poll asks again.
    if (!response || [403, 404, 429].includes(response.status) || response.status >= 500) return undefined
    const body = response.ok ? await response.json().catch(() => null) : null
    if (typeof body?.authorization_code !== 'string' || typeof body.code_verifier !== 'string')
      throw new CredentialRefused(`code endpoint answered ${response.status}`)
    return { code: body.authorization_code, verifier: body.code_verifier }
  }

  /** Like {@link exchange}, for an approved one-time code. This flow has no nonce. */
  async exchangeDevice(approved: {
    code: string
    verifier: string
  }): Promise<Tokens & Identity & { chatgptAccount: string }> {
    const tokens = await this.token(CODEX_CLIENT, {
      grant_type: 'authorization_code',
      code: approved.code,
      code_verifier: approved.verifier,
      redirect_uri: this.auth + '/deviceauth/callback',
    })
    const { payload, ...identity } = await this.identify(CODEX_CLIENT.clientId, tokens)
    const claims = payload['https://api.openai.com/auth'] as { chatgpt_account_id?: unknown } | undefined
    const chatgptAccount = claims?.chatgpt_account_id
    // It becomes a header.
    if (typeof chatgptAccount !== 'string' || !/^[\w-]+$/.test(chatgptAccount))
      throw new CredentialRefused('no ChatGPT account', tokens.refresh)
    return { ...tokens, ...identity, chatgptAccount }
  }

  /** Proves that OpenAI made the ID token for this client. */
  private async identify(clientId: string, tokens: Tokens) {
    if (!tokens.idToken) throw new CredentialRefused('no ID token', tokens.refresh)
    this.keys ??= createRemoteJWKSet(new URL(this.auth + '/.well-known/jwks.json'))
    const { payload } = await jwtVerify(tokens.idToken, this.keys, {
      issuer: this.auth,
      audience: clientId,
      algorithms: ['RS256'],
      requiredClaims: ['sub', 'exp'],
    }).catch(() => {
      throw new CredentialRefused('ID token not valid', tokens.refresh)
    })
    return { payload, idToken: tokens.idToken, subject: payload.sub as string }
  }

  refresh(client: Client, refreshToken: string): Promise<Tokens> {
    return this.token(client, { grant_type: 'refresh_token', refresh_token: refreshToken })
  }

  /** Whether OpenAI confirmed that the session has ended. */
  async revoke({ clientId, kind }: Client, refreshToken: string): Promise<boolean> {
    try {
      const session = { token: refreshToken, token_type_hint: 'refresh_token', client_id: clientId }
      // For Codex's client, OpenAI answers 200 to a form even if the token means nothing to it. It checks JSON.
      const { ok } = await this.post(OAUTH[kind ?? 'browser'] + '/revoke', session, !!kind)
      return ok
    } catch {
      return false
    }
  }

  async models(api: string, credential: string, chatgptAccount?: string): Promise<string[]> {
    const { url, headers } = openAiRequest(api, '/models', credential, chatgptAccount)
    const response = await fetch(url, {
      headers,
      redirect: 'error',
      signal: AbortSignal.timeout(15_000),
    }).catch(() => {
      throw new ServiceUnavailableException('Could not reach the model provider. Try again.')
    })
    if (response.status === 401) throw new CredentialRefused('models refused')
    // A policy, a region or a restricted key. The credential itself still works.
    if (response.status === 403)
      throw new ConflictException('The model provider does not let this account list its models.')
    const body = response.ok ? await response.json().catch(() => null) : null
    // A ChatGPT account answers with `models`, in the order to show them; an API key answers with `data`.
    if (Array.isArray(body?.models))
      return body.models.flatMap((m: { slug?: unknown; visibility?: unknown }) =>
        m.visibility === 'list' && typeof m.slug === 'string' ? [m.slug] : [],
      )
    if (!Array.isArray(body?.data))
      throw new ServiceUnavailableException('The model provider did not list its models. Try again.')
    const ids: string[] = body.data.flatMap((m: { id?: unknown }) => (typeof m.id === 'string' ? [m.id] : []))
    return api === OPENAI_API
      ? ids
          .filter((id) => CHAT_MODEL.test(id) && !OTHER_USE.test(id))
          .sort()
          .reverse()
      : ids
  }

  private post(path: string, fields: Record<string, string>, json = false): Promise<Response> {
    return fetch(this.auth + path, {
      method: 'POST',
      ...(json && { headers: { 'content-type': 'application/json' } }),
      body: json ? JSON.stringify(fields) : new URLSearchParams(fields),
      redirect: 'error',
      signal: AbortSignal.timeout(10_000),
    })
  }

  private device(step: 'usercode' | 'token', body: Record<string, string>): Promise<Response> {
    return this.post(`/api/accounts/deviceauth/${step}`, body, true)
  }

  private async token({ clientId, kind }: Client, grant: Record<string, string>): Promise<Tokens> {
    const fields = { ...grant, client_id: clientId, ...(!kind && { resource: OPENAI_API }) }
    const unreachable = () => new ServiceUnavailableException('Could not reach OpenAI. Try again.')
    let response: Response
    let body: Record<string, unknown> | null
    try {
      // Codex sends a code as a form and a renewal as JSON.
      response = await this.post(OAUTH[kind ?? 'browser'] + '/token', fields, !!kind && !!grant.refresh_token)
      body = await response.json().catch(() => null)
    } catch (error) {
      if (NOT_SENT.includes((error as { cause?: { code?: string } }).cause?.code ?? '')) throw unreachable()
      // Like Codex, asks again with the same token. If it was used up, OpenAI says so then.
      if (kind) throw unreachable()
      // OpenAI may have used up the token without us seeing the new one.
      throw new CredentialRefused('no answer')
    }
    // A code or a refresh token works once, so only these answers leave it usable.
    if (response.status === 429 || response.status >= 500 || body?.error === 'invalid_client') throw unreachable()
    if (kind && !response.ok && response.status !== 401 && !SESSION_ENDED.includes(errorCode(body))) throw unreachable()
    const { access_token, id_token, expires_in, scope } = body ?? {}
    // Codex keeps the refresh token when a renewal brings no new one.
    const refresh_token = body?.refresh_token ?? (kind && response.ok ? grant.refresh_token : undefined)
    if (!response.ok || typeof access_token !== 'string' || typeof refresh_token !== 'string')
      throw new CredentialRefused(
        `token endpoint answered ${response.status}`,
        typeof refresh_token === 'string' ? refresh_token : undefined,
      )
    if (!kind && typeof scope === 'string' && !scope.split(' ').includes(PLAN_USE))
      throw new CredentialRefused('ChatGPT plan use was not allowed', refresh_token)
    return {
      access: access_token,
      refresh: refresh_token,
      ...(typeof id_token === 'string' && { idToken: id_token }),
      expiresIn: (kind && secondsLeft(access_token)) || Number(expires_in) || 3600,
    }
  }
}

/** OpenAI writes an error as `{error: "code"}`, `{error: {code}}` or `{code}`. */
function errorCode(body: Record<string, unknown> | null): string {
  const error = body?.error ?? body
  const code = typeof error === 'object' ? (error as { code?: unknown } | null)?.code : error
  return String(code).toLowerCase()
}

/** Only to know when to renew, so the signature does not matter. */
function secondsLeft(accessToken: string): number | undefined {
  try {
    const { exp } = decodeJwt(accessToken)
    return exp && Math.max(exp - Math.floor(Date.now() / 1000), 1)
  } catch {
    return undefined
  }
}
