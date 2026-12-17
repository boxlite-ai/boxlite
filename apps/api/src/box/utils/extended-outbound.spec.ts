import { claimableOutbound, DUAL_STACK, EXTENDED_OUTBOUND, placement } from './extended-outbound'

describe('native outbound placement', () => {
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
      const job = { payload: JSON.stringify({ outbound: { allow_net: allow, deny_net: deny } }) }
      expect(claimableOutbound(job, [EXTENDED_OUTBOUND])).toBe(!native)
      expect(claimableOutbound(job, [DUAL_STACK])).toBe(false)
      expect(claimableOutbound(job, [EXTENDED_OUTBOUND, DUAL_STACK])).toBe(true)
    }
  })
})
