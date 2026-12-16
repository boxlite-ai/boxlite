import { AsyncLocalStorage } from 'node:async_hooks'
import { createHmac } from 'node:crypto'
import { billingAdmission } from '../../box/services/billing-admission'
import {
  INSUFFICIENT_BALANCE_CODE,
  INSUFFICIENT_BALANCE_MESSAGE,
  InsufficientBalanceError,
} from '../../box/errors/insufficient-balance.error'
import type { DeploymentKind, EnvRow } from './db'
import { fail, HttpError } from './errors'

export function balanceError(): HttpError {
  return fail(INSUFFICIENT_BALANCE_CODE, INSUFFICIENT_BALANCE_MESSAGE)
}

export function isBalanceError(err: unknown): boolean {
  return err instanceof InsufficientBalanceError || (err instanceof HttpError && err.code === INSUFFICIENT_BALANCE_CODE)
}

export function assertAppComputeAllowed(org: string): void {
  if (billingAdmission.isBlocked(org)) throw balanceError()
}

export function assertDeploymentAllowed(org: string, env: EnvRow, kind: DeploymentKind): void {
  if (kind !== 'apply' || (env.active_box_id && env.live_release)) assertAppComputeAllowed(org)
}

interface DeploymentScope {
  envId: string
  organization: string
  replacement: boolean
  boxUrl?: string
}

const deployment = new AsyncLocalStorage<DeploymentScope>()

export function inDeployment<T>(
  envId: string,
  organization: string,
  replacement: boolean,
  run: () => Promise<T>,
): Promise<T> {
  return deployment.run({ envId, organization, replacement }, run)
}

export function assertProvisioningAllowed(org: string, envId?: string): void {
  const job = deployment.getStore()
  if (job?.replacement && job.envId === envId && job.organization === org) return
  assertAppComputeAllowed(org)
}

export function bindReplacementTunnel(envId: string, boxUrl: string): void {
  const job = deployment.getStore()
  if (job?.replacement && job.envId === envId) job.boxUrl = boxUrl
}

export function supervisorBillingHeaders(
  boxUrl: string,
  method: string,
  path: string,
  key?: string,
): Record<string, string> {
  const job = deployment.getStore()
  if (!job) return {}
  if (!job.replacement || job.boxUrl !== boxUrl || !key) {
    assertAppComputeAllowed(job.organization)
    return {}
  }
  const expires = String(Math.floor(Date.now() / 1000) + 30)
  const data = ['boxlite-replacement-v1', expires, method, new URL(boxUrl).hostname.toLowerCase(), path].join('\n')
  const mac = createHmac('sha256', key).update(data).digest('hex')
  return { 'X-BoxLite-Replacement-Proof': expires + '.' + mac }
}
