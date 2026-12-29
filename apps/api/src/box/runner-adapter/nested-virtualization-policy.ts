import type { RunnerAdapter } from './runnerAdapter'

/** Capability discovery failure leaves nesting off without changing the selected VMM. */
export async function resolveNestedVirtualization(
  runner: Pick<RunnerAdapter, 'runnerInfo'>,
  timeoutMs: number,
): Promise<boolean> {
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
