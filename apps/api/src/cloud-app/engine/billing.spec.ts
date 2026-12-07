import { createHmac } from 'node:crypto'
import { billingAdmission } from '../../box/services/billing-admission'
import { assertProvisioningAllowed, bindReplacementTunnel, inDeployment } from './billing'
import { HttpSupervisorClient } from './supervisor'

describe('replacement supervisor admission', () => {
  afterEach(() => {
    billingAdmission.replace([])
    jest.restoreAllMocks()
  })

  it('allows only the admitted replacement to finish provisioning for a blocked organization', async () => {
    await inDeployment('main', 'org', true, async () => {
      billingAdmission.replace(['org', 'other-org'])
      expect(() => assertProvisioningAllowed('org', 'main')).not.toThrow()
      expect(() => assertProvisioningAllowed('org', 'preview')).toThrow(
        'Insufficient balance. Top up your organization to continue.',
      )
      expect(() => assertProvisioningAllowed('other-org', 'main')).toThrow(
        'Insufficient balance. Top up your organization to continue.',
      )
    })
    expect(() => assertProvisioningAllowed('org', 'main')).toThrow(
      'Insufficient balance. Top up your organization to continue.',
    )
  })

  it('signs only worker requests to the replacement tunnel for an admitted replacement', async () => {
    const key = 'test-proxy-service-key'
    const target = 'https://7777-new-box.example.test'
    const fetch = jest.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json({ ok: true }))
    const supervisor = new HttpSupervisorClient(async () => ({}), key)
    await inDeployment('env', 'org', true, async () => {
      await supervisor.health(target, 'control')
      bindReplacementTunnel('env', target)
      billingAdmission.replace(['org'])
      await supervisor.deploy(target, 'control', 2)
      await supervisor.activate(target, 'control', 2)
      await expect(supervisor.health('https://other.example.test', 'control')).rejects.toMatchObject({
        code: 'insufficient_balance',
      })
    })
    await supervisor.health(target, 'control')
    expect(fetch).toHaveBeenCalledTimes(4)
    const proof = (index: number) => new Headers(fetch.mock.calls[index][1]?.headers).get('X-BoxLite-Replacement-Proof')
    expect(proof(0)).toBeNull()
    for (const [index, path] of [
      [1, 'deploy'],
      [2, 'activate'],
    ] as const) {
      const [expiry, mac] = proof(index)!.split('.')
      expect(Number(expiry)).toBeGreaterThan(Date.now() / 1000)
      expect(mac).toBe(
        createHmac('sha256', key)
          .update(
            ['boxlite-replacement-v1', expiry, 'POST', new URL(target).hostname, '/.boxlite/sv/' + path].join('\n'),
          )
          .digest('hex'),
      )
    }
    expect(proof(3)).toBeNull()
  })
})
