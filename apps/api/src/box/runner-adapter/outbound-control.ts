import { BadRequestException, HttpException, ServiceUnavailableException } from '@nestjs/common'
import { isIPv6 } from 'node:net'
import type { CreateBoxDTO, RecoverBoxDTO } from '@boxlite-ai/runner-api-client'
import { Runner } from '../entities/runner.entity'
import { isInvalidNumericOutboundHost, validateNetworkAllowList } from '../utils/network-validation.util'
import { OutboundPolicy } from './network-policy'

const OUTBOUND_WRITE_BYTES = 64 * 1024
const OUTBOUND_STATUS_BYTES = 2 * 1024 * 1024

export function outboundPolicyFitsRunner(policy: OutboundPolicy): boolean {
  return Buffer.byteLength(JSON.stringify(policy)) <= OUTBOUND_WRITE_BYTES
}

export type OutboundSnapshot = { revision: string; policy: OutboundPolicy }
export type OutboundPhase = 'pending' | 'confirmed' | 'uncertain'
export type OutboundStatus = {
  persisted: OutboundSnapshot
  observed: (OutboundSnapshot & { application_state: OutboundPhase }) | null
  application_state: OutboundPhase
  pending_revision?: string
  boot_id?: string
  recovery?: boolean
}

export type CompleteOutboundPolicy = OutboundPolicy & { deny_net?: string[] }
export type CompleteOutboundSnapshot = {
  revision: string
  admission: 'legacy' | 'extended_ipv4' | 'extended_dual_stack'
  ipv6?: { interface: 'eth0'; guest: string; gateway: string }
  policy: OutboundPolicy & { deny_net: string[] }
}

export function completeLegacySnapshot(snapshot: OutboundSnapshot): CompleteOutboundSnapshot {
  return { revision: snapshot.revision, admission: 'legacy', policy: { ...snapshot.policy, deny_net: [] } }
}

export type PreparedOutboundCreate = { snapshot: CompleteOutboundSnapshot; deny_present: boolean }

export type HostedOutboundAttempt = {
  incarnation: string
  attempt_id: string
  generation: number
  previous: CompleteOutboundSnapshot
  candidate: PreparedOutboundCreate
}

export type HostedOutboundCommand =
  | { operation: 'prepare'; previous: CompleteOutboundSnapshot; revision: string; policy: CompleteOutboundPolicy }
  | { operation: 'apply' | 'cancel' | 'reconcile' | 'finalize'; attempt: HostedOutboundAttempt }
  | { operation: 'restore'; attempt: HostedOutboundAttempt; revision: string }

export type HostedOutboundReceipt =
  | { outcome: 'prepared'; candidate: PreparedOutboundCreate }
  | { outcome: 'pending' | 'cancelled' }
  | { outcome: 'applied' | 'restored' | 'finalized'; snapshot: CompleteOutboundSnapshot }

export type CompleteCreateAttempt = {
  incarnation: string
  attempt_id: string
  generation: number
  prepared: PreparedOutboundCreate
  job_id?: string
  claim_id?: string
}

export type CompleteCreateBox = Omit<CreateBoxDTO, 'outboundEnabled' | 'outboundAllowNet' | 'skipStart'>

export type CompleteCreateOutcome =
  | { outcome: 'pending' }
  | { outcome: 'installed'; snapshot: CompleteOutboundSnapshot }
  | { outcome: 'no_effect'; failure?: 'unsupported' }
export type CompleteOutboundStatus = {
  persisted: CompleteOutboundSnapshot
  observed: { snapshot: CompleteOutboundSnapshot; application_state: OutboundPhase } | null
  application_state: OutboundPhase
  pending_revision?: string
  observation_error?: string
}

export interface OutboundControl {
  status(timeoutMs?: number): Promise<OutboundStatus>
  replace(
    expected: string,
    candidate: OutboundSnapshot,
    signal?: AbortSignal,
  ): Promise<'applied' | 'precondition_failed'>
  recover(
    bootId: string,
    expected: string,
    candidate: OutboundSnapshot,
    signal?: AbortSignal,
  ): Promise<'applied' | 'precondition_failed'>
}

export function validOutboundRevision(value: unknown): value is string {
  return typeof value === 'string' && /^[A-Za-z0-9_-]{1,128}$/.test(value)
}

export function sameOutboundSnapshot(left: OutboundSnapshot, right: OutboundSnapshot): boolean {
  return left.revision === right.revision && sameOutboundPolicy(left.policy, right.policy)
}

export function sameCompleteOutboundSnapshot(left: CompleteOutboundSnapshot, right: CompleteOutboundSnapshot): boolean {
  return (
    left.revision === right.revision &&
    left.admission === right.admission &&
    left.ipv6?.interface === right.ipv6?.interface &&
    left.ipv6?.guest === right.ipv6?.guest &&
    left.ipv6?.gateway === right.ipv6?.gateway &&
    sameOutboundPolicy(left.policy, right.policy) &&
    left.policy.deny_net.length === right.policy.deny_net.length &&
    left.policy.deny_net.every((rule, index) => rule === right.policy.deny_net[index])
  )
}

export function sameOutboundPolicy(left: OutboundPolicy, right: OutboundPolicy): boolean {
  return (
    left.mode === right.mode &&
    left.allow_net.length === right.allow_net.length &&
    left.allow_net.every((rule, index) => rule === right.allow_net[index])
  )
}

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function observedPolicy(value: unknown): value is OutboundPolicy {
  if (!record(value) || Object.keys(value).some((key) => !['mode', 'allow_net'].includes(key))) return false
  if (!['enabled', 'disabled'].includes(value.mode as string) || !Array.isArray(value.allow_net)) return false
  return value.allow_net.every((rule) => typeof rule === 'string')
}

function policy(value: unknown): value is OutboundPolicy {
  if (!observedPolicy(value) || value.allow_net.some((rule) => !rule || rule !== rule.trim())) return false
  if (value.mode === 'disabled' && value.allow_net.length) return false
  try {
    validateNetworkAllowList(value.allow_net)
    return true
  } catch {
    return false
  }
}

export function validOutboundSnapshot(value: unknown): value is OutboundSnapshot {
  return record(value) && validOutboundRevision(value.revision) && policy(value.policy)
}

export function validOutboundObservation(value: unknown): value is OutboundSnapshot {
  return record(value) && validOutboundRevision(value.revision) && observedPolicy(value.policy)
}

function phase(value: unknown): value is OutboundPhase {
  return ['pending', 'confirmed', 'uncertain'].includes(value as string)
}

function completeRuleList(value: unknown, canonical: boolean): value is string[] {
  return (
    Array.isArray(value) &&
    value.length <= 64 &&
    value.every((rule) => typeof rule === 'string' && rule.trim() !== '' && (!canonical || rule === rule.trim()))
  )
}

export function validCompleteOutboundPolicy(value: unknown): value is CompleteOutboundPolicy {
  return (
    record(value) &&
    Object.keys(value).every((key) => ['mode', 'allow_net', 'deny_net'].includes(key)) &&
    (value.mode === 'enabled' || value.mode === 'disabled') &&
    completeRuleList(value.allow_net, false) &&
    (value.mode !== 'disabled' || value.allow_net.length === 0) &&
    (value.deny_net === undefined || completeRuleList(value.deny_net, false))
  )
}

export function validPublicCompleteOutboundPolicy(value: unknown): value is CompleteOutboundPolicy {
  return (
    validCompleteOutboundPolicy(value) &&
    !value.allow_net.some(isInvalidNumericOutboundHost) &&
    !value.deny_net?.some(isInvalidNumericOutboundHost)
  )
}

function ulaSegments(address: unknown): number[] | undefined {
  if (typeof address !== 'string' || !/^fd[0-9a-f]{2}:[0-9a-f:]+$/i.test(address) || !isIPv6(address)) {
    return undefined
  }
  const [leading, trailing] = address.split('::')
  const segments = leading.split(':').map((part) => Number.parseInt(part, 16))
  if (trailing === undefined) return segments
  const suffix = trailing === '' ? [] : trailing.split(':').map((part) => Number.parseInt(part, 16))
  return [...segments, ...Array<number>(8 - segments.length - suffix.length).fill(0), ...suffix]
}

function validIpv6LinkPlan(plan: unknown): boolean {
  if (!record(plan) || Object.keys(plan).length !== 3 || plan.interface !== 'eth0') return false
  const guest = ulaSegments(plan.guest)
  const gateway = ulaSegments(plan.gateway)
  if (!guest || !gateway || !guest.slice(0, 4).every((segment, index) => segment === gateway[index])) return false
  const guestHost = guest.slice(4)
  const gatewayHost = gateway.slice(4)
  return (
    guestHost.some((segment) => segment !== 0) &&
    gatewayHost.some((segment) => segment !== 0) &&
    guestHost.some((segment, index) => segment !== gatewayHost[index])
  )
}

export function validCompleteOutboundSnapshot(value: unknown): value is CompleteOutboundSnapshot {
  if (
    !record(value) ||
    Object.keys(value).some((key) => !['revision', 'admission', 'policy', 'ipv6'].includes(key)) ||
    !validOutboundRevision(value.revision) ||
    !validCompleteOutboundPolicy(value.policy) ||
    !completeRuleList(value.policy.deny_net, true)
  ) {
    return false
  }
  if (value.admission === 'extended_dual_stack') {
    return validIpv6LinkPlan(value.ipv6) && completeRuleList(value.policy.allow_net, true)
  }
  if (value.ipv6 !== undefined) return false
  // Legacy snapshots retain their stored spelling. Runtime canonicalizes extended rules.
  if (value.admission === 'legacy') {
    return value.policy.deny_net.length === 0 && policy({ mode: value.policy.mode, allow_net: value.policy.allow_net })
  }
  return value.admission === 'extended_ipv4' && completeRuleList(value.policy.allow_net, true)
}

export function validPreparedOutboundCreate(value: unknown): value is PreparedOutboundCreate {
  return validPreparedOutbound(value) && value.snapshot.admission !== 'legacy'
}

export function validPreparedOutbound(value: unknown): value is PreparedOutboundCreate {
  return (
    record(value) &&
    typeof value.deny_present === 'boolean' &&
    validCompleteOutboundSnapshot(value.snapshot) &&
    value.snapshot.revision !== 'initial' &&
    (value.deny_present || value.snapshot.policy.deny_net.length === 0)
  )
}

export function validCompleteCreateAttempt(value: unknown): value is CompleteCreateAttempt {
  return (
    record(value) &&
    validOutboundRevision(value.incarnation) &&
    validOutboundRevision(value.attempt_id) &&
    typeof value.generation === 'number' &&
    Number.isSafeInteger(value.generation) &&
    value.generation > 0 &&
    ((value.job_id === undefined && value.claim_id === undefined) ||
      (validOutboundRevision(value.job_id) && validOutboundRevision(value.claim_id))) &&
    validPreparedOutboundCreate(value.prepared)
  )
}

function sameCreateAttempt(left: CompleteCreateAttempt, right: CompleteCreateAttempt): boolean {
  return (
    left.incarnation === right.incarnation &&
    left.attempt_id === right.attempt_id &&
    left.generation === right.generation &&
    left.job_id === right.job_id &&
    left.claim_id === right.claim_id &&
    left.prepared.deny_present === right.prepared.deny_present &&
    sameCompleteOutboundSnapshot(left.prepared.snapshot, right.prepared.snapshot)
  )
}

export function decodeCompleteCreateOutcome(body: unknown, attempt: CompleteCreateAttempt): CompleteCreateOutcome {
  if (!record(body) || !validCompleteCreateAttempt(body.attempt) || !sameCreateAttempt(attempt, body.attempt)) {
    throw new ServiceUnavailableException('Runner did not return proof for the exact complete create attempt')
  }
  switch (body.outcome) {
    case 'installed':
      if (
        body.failure === undefined &&
        validCompleteOutboundSnapshot(body.snapshot) &&
        sameCompleteOutboundSnapshot(attempt.prepared.snapshot, body.snapshot)
      ) {
        return { outcome: 'installed', snapshot: body.snapshot }
      }
      break
    case 'no_effect':
      if (body.snapshot === undefined && (body.failure === undefined || body.failure === 'unsupported')) {
        return body.failure === 'unsupported'
          ? { outcome: 'no_effect', failure: 'unsupported' }
          : { outcome: 'no_effect' }
      }
      break
    case 'pending':
      if (body.snapshot === undefined && body.failure === undefined) return { outcome: 'pending' }
      break
  }
  throw new ServiceUnavailableException('Runner returned inconsistent complete create proof')
}

export function runnerOutboundEndpoint(runner: Runner): string | undefined {
  return (runner.apiUrl || runner.proxyUrl)?.replace(/\/$/, '')
}

/** A bounded, revision-required control channel; a transport error has an unknown application outcome. */
export class RunnerOutboundControl implements OutboundControl {
  private readonly url: string

  constructor(
    private readonly runner: Runner,
    private readonly boxId: string,
  ) {
    const endpoint = runnerOutboundEndpoint(runner)
    if (!endpoint) throw new ServiceUnavailableException('Runner has no control endpoint')
    this.url = `${endpoint}/v1/boxes/${encodeURIComponent(boxId)}/network/outbound`
  }

  async createComplete(attempt: CompleteCreateAttempt, box: CompleteCreateBox): Promise<CompleteCreateOutcome> {
    if (box.id !== this.boxId) throw new BadRequestException('Complete create target differs from its control URL')
    return this.completeCreateRequest('/complete/create', attempt, { attempt, box })
  }

  async cancelCompleteCreate(attempt: CompleteCreateAttempt): Promise<CompleteCreateOutcome> {
    return this.completeCreateRequest('/complete/cancel-create', attempt, attempt)
  }

  async rebuild(
    snapshot: CompleteOutboundSnapshot,
    stamp: number,
    box: Omit<RecoverBoxDTO, 'outboundEnabled' | 'outboundAllowNet'>,
  ): Promise<void> {
    const { response, body } = await this.request('/complete/rebuild', 'POST', {
      body: JSON.stringify({ snapshot, stamp, box }),
    })
    this.checkResponse(response, body, true)
    if (!validCompleteOutboundSnapshot(body) || !sameCompleteOutboundSnapshot(snapshot, body)) {
      throw new ServiceUnavailableException('Runner did not confirm the complete rebuild snapshot')
    }
  }

  async hostedOutbound(command: HostedOutboundCommand): Promise<HostedOutboundReceipt> {
    const { response, body } = await this.request('/complete/replace-control', 'POST', {
      body: JSON.stringify(command),
    })
    this.checkResponse(response, body, true)
    if (record(body)) {
      switch (body.outcome) {
        case 'prepared':
          if (
            command.operation === 'prepare' &&
            validPreparedOutbound(body.candidate) &&
            body.candidate.snapshot.revision === command.revision &&
            body.candidate.deny_present === (command.policy.deny_net !== undefined) &&
            body.candidate.snapshot.policy.mode === command.policy.mode &&
            body.candidate.snapshot.policy.allow_net.length === command.policy.allow_net.length &&
            body.candidate.snapshot.policy.deny_net.length === (command.policy.deny_net?.length ?? 0)
          ) {
            return { outcome: 'prepared', candidate: body.candidate }
          }
          break
        case 'pending':
        case 'cancelled':
          if (command.operation !== 'prepare') return { outcome: body.outcome }
          break
        case 'applied':
        case 'restored':
        case 'finalized':
          if (command.operation !== 'prepare' && validCompleteOutboundSnapshot(body.snapshot)) {
            return { outcome: body.outcome, snapshot: body.snapshot }
          }
      }
    }
    throw new ServiceUnavailableException('Runner returned invalid hosted outbound receipt')
  }

  private async completeCreateRequest(
    path: '/complete/create' | '/complete/cancel-create',
    attempt: CompleteCreateAttempt,
    payload: unknown,
  ): Promise<CompleteCreateOutcome> {
    if (!validCompleteCreateAttempt(attempt)) throw new BadRequestException('Invalid complete create attempt')
    const { response, body } = await this.request(path, 'POST', { body: JSON.stringify(payload) })
    this.checkResponse(response, body, true)
    return decodeCompleteCreateOutcome(body, attempt)
  }

  async prepareCreate(revision: string, request: CompleteOutboundPolicy): Promise<PreparedOutboundCreate> {
    if (!validOutboundRevision(revision) || revision === 'initial' || !validCompleteOutboundPolicy(request)) {
      throw new BadRequestException('A valid revision and complete outbound create policy are required')
    }
    const { response, body } = await this.request('/complete/prepare-create', 'POST', {
      headers: { 'X-Boxlite-Outbound-Revision': revision },
      body: JSON.stringify(request),
    })
    this.checkResponse(response, body, true)
    if (
      !record(body) ||
      !validCompleteOutboundSnapshot(body.snapshot) ||
      body.deny_present !== (request.deny_net !== undefined) ||
      body.snapshot.revision !== revision ||
      body.snapshot.admission === 'legacy' ||
      body.snapshot.policy.mode !== request.mode ||
      body.snapshot.policy.allow_net.length !== request.allow_net.length ||
      body.snapshot.policy.deny_net.length !== (request.deny_net?.length ?? 0)
    ) {
      throw new ServiceUnavailableException('Runner returned invalid prepared outbound create identity')
    }
    return { snapshot: body.snapshot, deny_present: body.deny_present }
  }

  async completeSnapshot(): Promise<CompleteOutboundSnapshot> {
    const { response, body } = await this.request('/complete', 'GET')
    this.checkResponse(response, body, true)
    if (!validCompleteOutboundSnapshot(body) || response.headers.get('etag') !== `"${body.revision}"`) {
      throw new ServiceUnavailableException('Runner returned invalid complete outbound snapshot')
    }
    return body
  }

  async completeStatus(): Promise<CompleteOutboundStatus> {
    const { response, body } = await this.request('/complete/status', 'GET')
    this.checkResponse(response, body, true)
    if (
      !record(body) ||
      !validCompleteOutboundSnapshot(body.persisted) ||
      !phase(body.application_state) ||
      (body.pending_revision !== undefined && !validOutboundRevision(body.pending_revision)) ||
      (body.observation_error !== undefined && typeof body.observation_error !== 'string') ||
      (body.observed !== null &&
        (!record(body.observed) ||
          !phase(body.observed.application_state) ||
          !validCompleteOutboundSnapshot(body.observed.snapshot)))
    ) {
      throw new ServiceUnavailableException('Runner returned invalid complete outbound status')
    }
    const result = body as CompleteOutboundStatus
    if (
      result.application_state === 'confirmed' &&
      (!result.observed ||
        result.pending_revision !== undefined ||
        result.observation_error !== undefined ||
        result.observed.application_state !== 'confirmed' ||
        !sameCompleteOutboundSnapshot(result.persisted, result.observed.snapshot))
    ) {
      throw new ServiceUnavailableException('Runner returned inconsistent confirmed complete outbound status')
    }
    return result
  }

  async status(timeoutMs?: number): Promise<OutboundStatus> {
    const { response, body } = await this.request('/status', 'GET', {}, timeoutMs, OUTBOUND_STATUS_BYTES)
    this.checkResponse(response, body)
    if (!record(body) || !Array.isArray(body.capabilities) || !body.capabilities.includes('revision-v1')) {
      throw new ServiceUnavailableException('Runner lacks revision-v1 outbound status')
    }
    if (
      !validOutboundObservation(body.persisted) ||
      !phase(body.application_state) ||
      (body.pending_revision !== undefined && !validOutboundRevision(body.pending_revision)) ||
      (body.boot_id !== undefined && !validOutboundRevision(body.boot_id)) ||
      (body.observed !== null &&
        (!record(body.observed) || !phase(body.observed.application_state) || !validOutboundObservation(body.observed)))
    ) {
      throw new ServiceUnavailableException('Runner returned invalid outbound status')
    }
    const result = body as unknown as OutboundStatus
    // A matching live identity is insufficient while Runtime still owns unfinished persistence.
    if (
      result.application_state === 'confirmed' &&
      (!result.observed ||
        result.pending_revision !== undefined ||
        result.observed.application_state !== 'confirmed' ||
        !sameOutboundSnapshot(result.persisted, result.observed) ||
        body.observation_error !== undefined)
    ) {
      throw new ServiceUnavailableException('Runner returned inconsistent confirmed outbound status')
    }
    const recovery = body.capabilities.includes('revision-recovery-v1')
    return { ...result, boot_id: recovery ? result.boot_id : undefined, recovery }
  }

  async replace(
    expected: string,
    candidate: OutboundSnapshot,
    signal?: AbortSignal,
  ): Promise<'applied' | 'precondition_failed'> {
    return this.write(expected, candidate, signal)
  }

  async recover(
    bootId: string,
    expected: string,
    candidate: OutboundSnapshot,
    signal?: AbortSignal,
  ): Promise<'applied' | 'precondition_failed'> {
    if (!validOutboundRevision(bootId)) throw new BadRequestException('A valid outbound boot identity is required')
    return this.write(expected, candidate, signal, bootId)
  }

  private async write(
    expected: string,
    candidate: OutboundSnapshot,
    signal?: AbortSignal,
    bootId?: string,
  ): Promise<'applied' | 'precondition_failed'> {
    if (
      !validOutboundRevision(expected) ||
      !validOutboundSnapshot(candidate) ||
      candidate.revision === expected ||
      candidate.revision === 'initial'
    ) {
      throw new BadRequestException('A valid expected revision and fresh outbound candidate are required')
    }
    const { response, body } = await this.request(bootId ? '/recovery' : '/snapshot', 'PUT', {
      headers: {
        'If-Match': `"${expected}"`,
        'X-Boxlite-Outbound-Revision': candidate.revision,
        ...(bootId ? { 'X-Boxlite-Outbound-Boot': bootId } : {}),
      },
      body: JSON.stringify(candidate.policy),
      signal,
    })
    if (response.status === 412) return 'precondition_failed'
    this.checkResponse(response, body)
    if (
      response.headers.get('etag') !== `"${candidate.revision}"` ||
      !policy(body) ||
      !sameOutboundPolicy(body, candidate.policy)
    ) {
      throw new ServiceUnavailableException('Runner did not acknowledge the exact outbound candidate')
    }
    return 'applied'
  }

  private checkResponse(response: Response, body: unknown, complete = false): void {
    if (response.status === 200) return
    const runnerError = record(body) && record(body.error) ? body.error : undefined
    const code = runnerError?.code
    if (complete && (code === 'unsupported' || (!code && [404, 405, 501].includes(response.status)))) {
      const message =
        code === 'unsupported' && runnerError?.message === 'backend lacks native IPv6 outbound support'
          ? 'Runner does not support native IPv6 outbound rules'
          : 'Runner does not support complete outbound control'
      throw new HttpException({ message, code: 'unsupported' }, 501)
    }
    if ([404, 405, 501].includes(response.status) && !code) {
      throw new HttpException(
        { message: 'Runner does not support revisioned outbound control', code: 'unsupported' },
        400,
      )
    }
    if (['invalid_argument', 'invalid_state', 'unsupported', 'not_found'].includes(code as string)) {
      throw new HttpException(
        { message: 'Runner refused revisioned outbound control', code },
        response.status >= 400 ? response.status : 503,
      )
    }
    throw new ServiceUnavailableException('Runner did not confirm revisioned outbound control')
  }

  private async request(
    path: string,
    method: string,
    init: { headers?: Record<string, string>; body?: string; signal?: AbortSignal } = {},
    timeoutMs = 10000,
    maxResponseBytes = OUTBOUND_WRITE_BYTES,
  ) {
    const controller = new AbortController()
    const deadline = setTimeout(() => controller.abort(), timeoutMs)
    const signal = init.signal ? AbortSignal.any([init.signal, controller.signal]) : controller.signal
    try {
      signal.throwIfAborted()
      const response = await fetch(this.url + path, {
        method,
        headers: { Authorization: `Bearer ${this.runner.apiKey}`, 'Content-Type': 'application/json', ...init.headers },
        body: init.body,
        redirect: 'error',
        signal,
      })
      // Refusal is complete at the headers; an error page must not turn it into an uncertain body timeout.
      if (response.status === 412) {
        await response.body?.cancel()
        return { response, body: null }
      }
      const reader = response.body?.getReader()
      const cancelBody = () => {
        void reader?.cancel().catch(() => undefined)
      }
      signal.addEventListener('abort', cancelBody, { once: true })
      const chunks: Uint8Array[] = []
      let size = 0
      try {
        if (reader)
          for (;;) {
            const { done, value } = await reader.read()
            if (done) break
            size += value.length
            if (size > maxResponseBytes) throw new Error('Outbound control response too large')
            chunks.push(value)
          }
      } finally {
        signal.removeEventListener('abort', cancelBody)
        await reader?.cancel().catch(() => undefined)
        reader?.releaseLock()
      }
      signal.throwIfAborted()
      const text = Buffer.concat(chunks).toString('utf8')
      let body: unknown = null
      try {
        body = JSON.parse(text)
      } catch {
        /* Untyped failures retain their HTTP classification. */
      }
      return { response, body }
    } catch {
      // Endpoint URLs, credentials, and upstream diagnostics stay out of public errors.
      throw new ServiceUnavailableException('Outbound control was not acknowledged; application is uncertain')
    } finally {
      clearTimeout(deadline)
    }
  }
}
