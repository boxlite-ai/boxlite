import { claimableOutbound, DUAL_STACK, EXTENDED_OUTBOUND, placement, restoreOutboundFields } from './extended-outbound'
import { JobType } from '../enums/job-type.enum'

describe('native outbound placement', () => {
  it('keeps ordinary recovery independent of extended placement and preserves an explicit port marker', () => {
    const box = { outboundEnabled: true, outboundAllowNet: ['example.org:443'] }
    const ordinary = restoreOutboundFields(box)
    expect(ordinary).toEqual({ ordinaryOutbound: { mode: 'enabled', allow_net: box.outboundAllowNet } })
    expect(restoreOutboundFields({ ...box, outboundEnabled: false })).toEqual({
      ordinaryOutbound: { mode: 'disabled', allow_net: [] },
    })
    const marked = restoreOutboundFields({ ...box, outboundDenyNet: [] })
    expect(marked).toEqual({ outbound: { mode: 'enabled', allow_net: box.outboundAllowNet, deny_net: [] } })
    for (const type of [JobType.IMPORT_BOX, JobType.IMPORT_CHECKPOINT]) {
      expect(claimableOutbound({ type, payload: JSON.stringify(ordinary) }, [])).toBe(true)
      expect(claimableOutbound({ type, payload: JSON.stringify(marked) }, [])).toBe(false)
    }
  })

  it.each([JobType.EXPORT_BOX, JobType.EXPORT_CHECKPOINT, JobType.UPLOAD_CHECKPOINT])(
    'allows %s after route loss without relaxing destination checks',
    (type) => {
      const payload = JSON.stringify({ outbound: { mode: 'enabled', deny_net: ['2001:db8::1'] } })
      const source = { type, payload }
      expect(claimableOutbound(source, [EXTENDED_OUTBOUND])).toBe(true)
      expect(claimableOutbound(source, [])).toBe(false)
      for (const target of [JobType.IMPORT_BOX, JobType.IMPORT_CHECKPOINT, JobType.CREATE_BOX, JobType.START_BOX]) {
        const destination = { type: target, payload }
        expect(claimableOutbound(destination, [EXTENDED_OUTBOUND])).toBe(false)
      }
    },
  )

  it.each([
    ['[::ffff:192.0.2.1]:443', false],
    ['::ffff:c000:201/112', false],
    ['example.net:443', false],
    ['2001:db8::1', true],
    ['[2606:4700::/32]:443', true],
  ] as const)('matches %s on either list', (rule, native) => {
    for (const [allow, deny] of [
      [[rule], []],
      [[], [rule]],
    ]) {
      const box = { outboundAllowNet: allow, outboundDenyNet: deny }
      expect(!!placement(box).requiresNativeIPv6).toBe(native)
      const job = {
        type: JobType.START_BOX,
        payload: JSON.stringify({ outbound: { allow_net: allow, deny_net: deny } }),
      }
      expect(claimableOutbound(job, [EXTENDED_OUTBOUND])).toBe(!native)
      expect(claimableOutbound(job, [DUAL_STACK])).toBe(false)
      expect(claimableOutbound(job, [EXTENDED_OUTBOUND, DUAL_STACK])).toBe(true)
    }
  })
})
