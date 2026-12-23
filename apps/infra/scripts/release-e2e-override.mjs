// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs'
import { pathToFileURL } from 'node:url'
import { linuxClients } from './release-candidate.mjs'

const environmentName = 'release-e2e-override'
const api = (...args) => JSON.parse(execFileSync('gh', ['api', ...args], { encoding: 'utf8' }))

// Check completeness at both levels. Missing nodes, duplicate IDs and a
// changing total cannot establish which reviews predate the approval gate.
async function pages(loadPage) {
  const nodes = new Map()
  const cursors = new Set()
  let cursor, total
  do {
    const page = await loadPage(cursor)
    assert.ok(Number.isSafeInteger(page.totalCount) && page.totalCount >= 0)
    total ??= page.totalCount
    assert.equal(page.totalCount, total)
    for (const node of page.nodes) {
      assert.ok(node?.id && !nodes.has(node.id), 'Missing or repeated GitHub node')
      nodes.set(node.id, node)
    }
    assert.equal(typeof page.pageInfo.hasNextPage, 'boolean')
    if (!page.pageInfo.hasNextPage) break
    cursor = page.pageInfo.endCursor
    assert.ok(cursor && !cursors.has(cursor), 'Incomplete GitHub pagination')
    cursors.add(cursor)
  } while (true)
  assert.equal(nodes.size, total, 'Incomplete GitHub history')
  return [...nodes.values()]
}

export async function reviewHistory(env, request = api) {
  const base = 'repos/' + env.GITHUB_REPOSITORY
  const run = await request(base + '/actions/runs/' + env.GITHUB_RUN_ID)
  assert.equal(String(run.id), env.GITHUB_RUN_ID)
  assert.equal(String(run.run_attempt), env.GITHUB_RUN_ATTEMPT)
  const target = await request(base + '/environments/' + environmentName)
  assert.equal(target.name, environmentName)
  assert.ok(target.node_id && run.node_id, 'Missing GitHub identity')
  const reviewers = target.protection_rules.find(rule => rule.type === 'required_reviewers')?.reviewers
  assert.ok(reviewers?.length, 'Waiver Environment requires reviewers')
  const connection = 'totalCount pageInfo { hasNextPage endCursor }'
  const environmentFields = connection + ' nodes { id name }'
  async function query(id, cursor, fragment) {
    const args = ['graphql', '-f', 'query=query($id:ID!, $after:String){node(id:$id){' + fragment + '}}', '-f', 'id=' + id]
    if (cursor) args.push('-f', 'after=' + cursor)
    const result = await request(...args)
    assert.ok(!result.errors && result.data?.node, 'Cannot read deployment review history')
    return result.data.node
  }
  const reviews = await pages(async cursor => {
    const node = await query(run.node_id, cursor, '... on WorkflowRun { runAttempt deploymentReviews(first:100, after:$after){' +
      connection + ' nodes { id state comment user { id login } environments(first:100){' + environmentFields + '} } } }')
    assert.equal(String(node.runAttempt), env.GITHUB_RUN_ATTEMPT)
    return node.deploymentReviews
  })
  const matching = []
  for (const review of reviews) {
    const environments = await pages(async cursor => cursor
      ? (await query(review.id, cursor, '... on DeploymentReview { environments(first:100, after:$after){' + environmentFields + '} }')).environments
      : review.environments)
    if (environments.some(item => item.id === target.node_id && item.name === environmentName)) matching.push(review)
  }
  return { environment: target.node_id, reviews: matching, reviewers }
}

export function subject(env) {
  const { GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT, E2E_ATTEMPT, CANDIDATE, DIGEST, TAG, SHA, EVIDENCE_ID } = env
  for (const value of [GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT, CANDIDATE, EVIDENCE_ID]) assert.match(value, /^[1-9]\d*$/)
  assert.equal(GITHUB_RUN_ATTEMPT, E2E_ATTEMPT, 'Failure evidence must come from the current attempt')
  assert.match(DIGEST, /^sha256:[a-f0-9]{64}$/)
  assert.match(SHA, /^[a-f0-9]{40}$/)
  assert.match(TAG, /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/)
  return { run: GITHUB_RUN_ID, attempt: GITHUB_RUN_ATTEMPT, candidate: CANDIDATE, digest: DIGEST,
    tag: TAG, sha: SHA, evidence: EVIDENCE_ID }
}

export function approveFailedTests(evidence, history, env, binding) {
  assert.deepEqual(binding.subject, subject(env), 'Waiver belongs to another request')
  assert.equal(binding.environment, history.environment, 'Waiver Environment changed')
  const { GITHUB_RUN_ID, E2E_ATTEMPT, CANDIDATE, DIGEST, TAG, SHA, PINS, EVIDENCE_ID } = env
  for (const [key, value] of Object.entries({
    status: 'failed', run: Number(GITHUB_RUN_ID), attempt: Number(E2E_ATTEMPT),
    candidate: Number(CANDIDATE), digest: DIGEST, tag: TAG, sha: SHA,
  })) assert.equal(evidence[key], value, 'Failure evidence differs from deployment: ' + key)

  const pins = JSON.parse(PINS)
  assert.equal(pins.tag, TAG)
  assert.equal(pins.sha, SHA)
  assert.deepEqual(evidence.images, pins.images)
  assert.deepEqual(evidence.runner, pins.runner)
  const clientTag = pins.runner.tag ?? TAG
  for (const name of Object.values(linuxClients(clientTag)).flat()) assert.match(evidence.clients[name], /^sha256:[a-f0-9]{64}$/)
  if (pins.runner.tag) assert.deepEqual(evidence.clients, pins.runner.clients, 'Tested clients differ from the selected Runner release')

  const { reviews, reviewers } = history
  const previous = new Set(binding.reviewIds)
  assert.ok(Array.isArray(binding.reviewIds) && previous.size === binding.reviewIds.length)
  assert.ok(binding.reviewIds.every(id => reviews.some(review => review.id === id)), 'Incomplete prior history')
  const fresh = reviews.filter(review => !previous.has(review.id))
  assert.equal(fresh.length, 1, 'Expected exactly one new waiver review')
  const [review] = fresh
  assert.equal(review.state, 'APPROVED')
  assert.ok(review.id && review.user?.login && review.user.id && reviewers.some(entry =>
    entry.type === 'User' && entry.reviewer.node_id === review.user.id), 'Expected a configured waiver reviewer')
  const reason = review.comment.trim()
  assert.ok(reason, 'Enter the waiver reason when approving the deployment')
  return { ...evidence, status: 'waived', approval: {
    reviewer: review.user.login, reason, evidence_id: EVIDENCE_ID, review_id: review.id,
  } }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const history = await reviewHistory(process.env)
  if (process.argv[2] === 'request') {
    const binding = { subject: subject(process.env), environment: history.environment, reviewIds: history.reviews.map(review => review.id) }
    appendFileSync(process.env.GITHUB_OUTPUT, 'binding=' + JSON.stringify(binding) + '\n')
  } else {
    const evidence = JSON.parse(readFileSync('e2e-evidence/acceptance.json', 'utf8'))
    const binding = JSON.parse(process.env.WAIVER_REQUEST)
    writeFileSync('acceptance.json', JSON.stringify(approveFailedTests(evidence, history, process.env, binding)) + '\n')
  }
}
