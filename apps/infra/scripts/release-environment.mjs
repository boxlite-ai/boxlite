// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { setTimeout as sleep } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'
import { sendSlack } from './release-pipeline.mjs'

const releaseTag = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/
const developmentRef = /^(?:#[1-9]\d*|[a-f0-9]{40})$/
const timeoutCodes = new Set(['ETIMEDOUT', 'UND_ERR_CONNECT_TIMEOUT', 'UND_ERR_HEADERS_TIMEOUT', 'UND_ERR_BODY_TIMEOUT'])
const problemCodes = new Set([
  'invalid_environment_request', 'invalid_release_token', 'release_workflow_denied',
  'environment_application_not_found', 'environment_set_conflict',
  'environment_set_unverified', 'environment_release_preparation_unverified', 'environment_control_unavailable',
])

function adminBase(url) {
  const base = URL.parse(url)
  if (base?.protocol === 'https:' && base.pathname !== '/' && base.href === base.origin + base.pathname)
    return base.href.replace(/\/$/, '')
}

export async function productionRunnerTag(adminApiUrl, getIDToken, request = fetch) {
  const base = adminBase(adminApiUrl)
  if (!base) throw new Error('The selected GitHub Environment must supply an HTTPS admin API base for the production Runner lookup')
  const token = await getIDToken('urn:boxlite:backoffice:prod:runner-version')
  if (!token) throw new Error('Missing Runner lookup OIDC token')
  const response = await request(base + '/v1/release/runner-version', {
    method: 'GET', headers: { Authorization: 'Bearer ' + token }, redirect: 'error', signal: AbortSignal.timeout(30_000),
  })
  if (response.status !== 200) throw new Error('Production Runner lookup failed: HTTP ' + response.status)
  const result = await response.json()
  if (result?.stage !== 'prod' || typeof result.runnerVersion !== 'string' || !releaseTag.test('v' + result.runnerVersion))
    throw new Error('Expected a single stable production Runner version')
  return 'v' + result.runnerVersion
}

// A timeout can follow a committed write. The same bearer identifies every replay.
export async function applyReleaseEnvironment(stage, ref, getIDToken, {
  adminApiUrl, request = fetch, wait = sleep, timeoutMs = 30_000,
} = {}) {
  if (!['dev', 'stage', 'prod'].includes(stage) || typeof ref !== 'string' || ref.length > 100 || /\s/.test(ref)
    || !(releaseTag.test(ref) || (stage !== 'prod' && developmentRef.test(ref))))
    return { attempts: 0, reason: 'Invalid deployment stage or ref' }

  const base = adminBase(adminApiUrl)
  if (!base)
    return { attempts: 0, reason: 'BACKOFFICE_ADMIN_API_URL must be an HTTPS admin API base in the selected GitHub Environment' }
  const endpoint = base + '/v1/environment/release'

  let token
  try {
    token = await getIDToken('urn:boxlite:backoffice:' + stage + ':environment-release')
    if (!token) throw new Error('Missing token')
  } catch {
    return { attempts: 0, reason: 'Could not obtain the release OIDC token' }
  }
  const headers = { Authorization: 'Bearer ' + token }
  for (let attempts = 1; ; attempts++) {
    const signal = AbortSignal.timeout(timeoutMs)
    let timeoutReason = 'Request timed out'
    try {
      const response = await request(endpoint, {
        method: 'POST', headers, signal, redirect: 'manual',
      })
      if (response.status === 504) {
        timeoutReason = 'HTTP 504'
        // A closed gateway connection still counts as a 504.
        await response.body?.cancel().catch(() => {})
      } else if (response.status !== 200) {
        // The received status settles retry eligibility even if the error body stalls.
        const problem = await response.json().catch(() => null)
        const code = problemCodes.has(problem?.code) ? ' ' + problem.code : ''
        const unverified = problem?.code === 'environment_set_unverified' || problem?.code === 'environment_release_preparation_unverified'
        const uncertain = attempts > 1 || unverified || (response.status === 409 && !problem) ? ' (write outcome unknown)' : ''
        return { attempts, reason: 'HTTP ' + response.status + code + uncertain }
      } else {
        const receipt = await response.json()
        if (receipt?.stage !== stage || typeof receipt.mstageVersion !== 'string' || !/^[\x21-\x7e]{1,1024}$/.test(receipt.mstageVersion))
          return { attempts, reason: 'Invalid success receipt (write outcome unknown)' }
        return { attempts, version: receipt.mstageVersion }
      }
    } catch (error) {
      const timedOut = signal.aborted || error?.name === 'TimeoutError' || timeoutCodes.has(error?.cause?.code ?? error?.code)
      if (!timedOut) {
        return { attempts, reason: 'Response unavailable or invalid (write outcome unknown)' }
      }
    }
    if (attempts === 4) return { attempts, reason: timeoutReason + ' (write outcome unknown)' }
    await wait(1000 * 2 ** (attempts - 1))
  }
}

export function notifyReleaseEnvironment(env, notify = sendSlack) {
  const run = env.GITHUB_SERVER_URL + '/' + env.GITHUB_REPOSITORY + '/actions/runs/' + env.GITHUB_RUN_ID
  const attempts = env.ATTEMPTS ? ' · POST attempts: ' + env.ATTEMPTS : ''
  const text = [
    'Release environment · ' + env.STAGE + ' · ' + env.REF,
    (env.REASON || 'Environment application was not verified') + attempts,
    'Continuing ' + env.OPERATION + ' with the latest mstage environment. ' + run,
  ].join('\n')
  return notify(env.SLACK_WEBHOOK_URL, { text })
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  await notifyReleaseEnvironment(process.env)
}
