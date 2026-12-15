import type { OrganizationService } from '../../organization/services/organization.service'
import type { RunnerAdapter } from './runnerAdapter'

/**
 * Choose this Cloud attempt only; capability failure falls back before dispatch.
 * The policy read is deliberately uncached: dispatch must see an administrator's
 * disable on every replica, since a nested Box is never downgraded afterwards.
 */
export async function resolveNestedVirtualization(
  organizationId: string,
  organizations: Pick<OrganizationService, 'readNestedVirtualizationPolicy'>,
  runner: Pick<RunnerAdapter, 'runnerInfo'>,
  timeoutMs: number,
): Promise<boolean> {
  if (!(await organizations.readNestedVirtualizationPolicy(organizationId))) return false
  const controller = new AbortController()
  let timeout: ReturnType<typeof setTimeout>
  try {
    const info = await Promise.race([
      runner.runnerInfo(controller.signal),
      new Promise<undefined>((resolve) => {
        timeout = setTimeout(() => {
          controller.abort()
          resolve(undefined)
        }, timeoutMs)
      }),
    ])
    return info?.nestedVirtualizationEnabled === true
  } catch {
    return false
  } finally {
    clearTimeout(timeout)
  }
}
