export type OutboundUdpMode = 'blocked' | 'proxy'

export type OutboundPolicy = { mode: 'enabled' | 'disabled'; allow_net: string[]; udp?: OutboundUdpMode }

export function proxiesUdp(policy: OutboundPolicy): boolean {
  return policy.mode === 'enabled' && policy.udp === 'proxy'
}
