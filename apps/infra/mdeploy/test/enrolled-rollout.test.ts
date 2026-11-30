import assert from 'node:assert/strict'
import test from 'node:test'
import { runnerPolicyCompliant } from '../src/runner-outbound-installation.ts'
import { ENROLLED_RUNNER_POLICY } from '../stack/runner-enrollment.ts'

test('matches the Runner binary policy bound to the assignment revision', () => {
  const assignment = {
    name: 'boxlite-app-test-runner-binary',
    revision: 'tested-revision',
    project: 'test-project',
    zone: 'us-east5-a',
    binaryPolicyId: ENROLLED_RUNNER_POLICY,
  }
  const report = (binaryPolicyId: string, revision = assignment.revision, state = 'COMPLIANT') => () => ({
    ok: true,
    status: 0,
    stderr: '',
    stdout: JSON.stringify({
      osPolicyAssignment: `projects/${assignment.project}/locations/${assignment.zone}/osPolicyAssignments/${assignment.name}@${revision}`,
      osPolicyCompliances: [binaryPolicyId, 'runner-nfs-client'].map((osPolicyId) => ({
        osPolicyId,
        complianceState: state,
      })),
    }),
  })
  assert.equal(runnerPolicyCompliant(report(ENROLLED_RUNNER_POLICY), 'test-runner', assignment), true)
  assert.equal(
    runnerPolicyCompliant(report(ENROLLED_RUNNER_POLICY, assignment.revision, 'NON_COMPLIANT'), 'test-runner', assignment),
    false,
  )
  assert.equal(runnerPolicyCompliant(report('runner-binary'), 'test-runner', assignment), undefined)
  assert.equal(
    runnerPolicyCompliant(report(ENROLLED_RUNNER_POLICY, 'older-revision', 'NON_COMPLIANT'), 'test-runner', assignment),
    undefined,
  )
  const missingReport = () => ({ ok: false, status: 1, stdout: '', stderr: 'NOT_FOUND' })
  assert.equal(runnerPolicyCompliant(missingReport, 'test-runner', assignment), undefined)
})
