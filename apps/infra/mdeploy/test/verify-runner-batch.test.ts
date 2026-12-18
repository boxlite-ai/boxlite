// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import assert from 'node:assert/strict'
import test from 'node:test'
import { waitForPolicyReports } from '../src/upgrade-runners.ts'

const location = 'projects/112233/locations/us-east1-c'
const batch = {
  project: 'project',
  zone: 'us-east1-c',
  assignment: 'canary',
  revision: 'rev1',
  identity: 'target',
  targets: ['123', '456'],
  osPolicies: [{ id: 'binary' }, { id: 'env' }],
  since: Date.parse('2026-12-01T01:00:00Z'),
  deadlineSeconds: 60,
  sleep: () => {},
  log: () => {},
}
function report(id: string) {
  return {
    name: `${location}/instances/${id}/osPolicyAssignments/canary/report`,
    osPolicyAssignment: `${location}/osPolicyAssignments/canary@rev1`,
    updateTime: '2026-12-01T01:00:01Z',
    osPolicyCompliances: batch.osPolicies.map(({ id }) => ({ osPolicyId: id, complianceState: 'COMPLIANT' })),
  }
}
const result = (data: object) => ({ ok: true, status: 0, stdout: JSON.stringify(data), stderr: '' })

test('a later report must prove the exact VM, assignment revision and every policy', () => {
  const good = report('456')
  for (const invalid of [
    report('123'),
    { ...good, name: good.name.replace('east1-c', 'east1-b') },
    { ...good, osPolicyAssignment: good.osPolicyAssignment + '0' },
    { ...good, updateTime: '2026-12-01T01:00:00Z' },
    { ...good, name: good.name.replace('112233', '445566') },
    {
      ...good,
      osPolicyCompliances: [...good.osPolicyCompliances, { osPolicyId: 'binary', complianceState: 'NON_COMPLIANT' }],
    },
    { ...good, updateTime: '2026-12-01T00:59:59Z' },
    { ...good, updateTime: undefined },
    { ...good, osPolicyCompliances: good.osPolicyCompliances.slice(1) },
    { ...good, osPolicyCompliances: good.osPolicyCompliances.map((item) => ({ ...item, complianceState: 'UNKNOWN' })) },
  ]) {
    const run = (_file: string, args: string[]) => result(args.includes('--instance=123') ? report('123') : invalid)
    assert.throws(() => waitForPolicyReports({ ...batch, run }), /456 did not report compliant/)
  }
  let polls = 0
  const run = (_file: string, args: string[]) => {
    polls++
    return result(args.includes('--instance=123') ? report('123') : polls > 2 ? good : {})
  }
  assert.equal(waitForPolicyReports({ ...batch, run }), 0)
  assert.equal(polls, 3)
  for (const invalid of [
    { targets: [] },
    { targets: ['123', '123'] },
    { since: NaN },
    { osPolicies: [] },
    { osPolicies: [batch.osPolicies[0], batch.osPolicies[0]] },
  ])
    assert.throws(() => waitForPolicyReports({ ...batch, run, ...invalid }), /Incomplete Runner batch/)
})
