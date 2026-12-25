// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, Injectable, ServiceUnavailableException } from '@nestjs/common'
import { createRemoteJWKSet, jwtVerify } from 'jose'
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
export type SignInAttempt = { clientId: string; redirectUri: string; verifier: string; nonce: string }

export const OPENAI_API = 'https://api.openai.com/v1'
/** What a new installation sends before OpenAI has issued it a client ID. */
export const FIRST_CLIENT_ID = 'dynamic_agent_client'
const PLAN_USE = 'chatgpt.tokens.use.direct'
const SCOPE = `openid profile email offline_access resource.invoke ${PLAN_USE}`

// The request never left, so the refresh token is still unused.
const NOT_SENT = ['ECONNREFUSED', 'ENOTFOUND', 'EAI_AGAIN', 'ENETUNREACH', 'EHOSTUNREACH', 'UND_ERR_CONNECT_TIMEOUT']

// A key lists every model OpenAI has. Agents need the ones that write code and call tools.
const CHAT_MODEL = /^(gpt-[5-9]|o[3-9]|codex)/
const OTHER_USE =
  /audio|realtime|transcribe|tts|image|search|embedding|moderation|instruct|chat-latest|-\d{4}-\d{2}-\d{2}$/

/**
 * "Sign in with ChatGPT" and the two API routes agents need.
 * https://developers.openai.com/siwc/token-sharing-open-source/sign-in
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
  async exchange(attempt: SignInAttempt, code: string): Promise<Tokens & { idToken: string; subject: string }> {
    const tokens = await this.token({
      grant_type: 'authorization_code',
      client_id: attempt.clientId,
      code,
      code_verifier: attempt.verifier,
      redirect_uri: attempt.redirectUri,
    })
    if (!tokens.idToken) throw new CredentialRefused('no ID token', tokens.refresh)
    this.keys ??= createRemoteJWKSet(new URL(this.auth + '/.well-known/jwks.json'))
    const { payload } = await jwtVerify(tokens.idToken, this.keys, {
      issuer: this.auth,
      audience: attempt.clientId,
      algorithms: ['RS256'],
      requiredClaims: ['sub', 'exp'],
    }).catch(() => {
      throw new CredentialRefused('ID token not valid', tokens.refresh)
    })
    if (payload.nonce !== attempt.nonce) throw new CredentialRefused('ID token from another sign-in', tokens.refresh)
    return { ...tokens, idToken: tokens.idToken, subject: payload.sub as string }
  }

  refresh(clientId: string, refreshToken: string): Promise<Tokens> {
    return this.token({ grant_type: 'refresh_token', client_id: clientId, refresh_token: refreshToken })
  }

  /** Whether OpenAI confirmed that the session has ended. */
  async revoke(clientId: string, refreshToken: string): Promise<boolean> {
    try {
      const { ok } = await this.post('/api/accounts/oauth/revoke', {
        token: refreshToken,
        token_type_hint: 'refresh_token',
        client_id: clientId,
      })
      return ok
    } catch {
      return false
    }
  }

  async models(api: string, credential: string): Promise<string[]> {
    const response = await fetch(api + '/models', {
      headers: { authorization: `Bearer ${credential}` },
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

  private post(path: string, form: Record<string, string>): Promise<Response> {
    return fetch(this.auth + path, {
      method: 'POST',
      body: new URLSearchParams(form),
      redirect: 'error',
      signal: AbortSignal.timeout(10_000),
    })
  }

  private async token(form: Record<string, string>): Promise<Tokens> {
    const unreachable = () => new ServiceUnavailableException('Could not reach OpenAI. Try again.')
    let response: Response
    let body: Record<string, unknown> | null
    try {
      response = await this.post('/api/accounts/oauth/token', { ...form, resource: OPENAI_API })
      body = await response.json().catch(() => null)
    } catch (error) {
      if (NOT_SENT.includes((error as { cause?: { code?: string } }).cause?.code ?? '')) throw unreachable()
      // OpenAI may have used up the token without us seeing the new one.
      throw new CredentialRefused('no answer')
    }
    // A code or a refresh token works once, so only these answers leave it usable.
    if (response.status === 429 || response.status >= 500 || body?.error === 'invalid_client') throw unreachable()
    const { access_token, refresh_token, id_token, expires_in, scope } = body ?? {}
    if (!response.ok || typeof access_token !== 'string' || typeof refresh_token !== 'string')
      throw new CredentialRefused(
        `token endpoint answered ${response.status}`,
        typeof refresh_token === 'string' ? refresh_token : undefined,
      )
    if (typeof scope === 'string' && !scope.split(' ').includes(PLAN_USE))
      throw new CredentialRefused('ChatGPT plan use was not allowed', refresh_token)
    return {
      access: access_token,
      refresh: refresh_token,
      ...(typeof id_token === 'string' && { idToken: id_token }),
      expiresIn: Number(expires_in) || 3600,
    }
  }
}
