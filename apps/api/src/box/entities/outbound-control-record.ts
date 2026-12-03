import type { OutboundSnapshot } from '../runner-adapter/outbound-control'
import type { OutboundUdpMode } from '../runner-adapter/network-policy'
import type { ManagedBinding, ManagedUpdate, SealedEvidence } from '../runner-adapter/protected-outbound'
import type { ProtectedBootKey, ProtectedBootReceipt } from '../runner-adapter/protected-runner'

export type ManagedBoot = {
  key: ProtectedBootKey
  generation: string
  nativeId?: string
}

export type BootstrapIntent = {
  key: ProtectedBootKey
  generation?: string
  proxyName?: string | null
  claim?: string
  launchJobId?: string
  launchDeadlineMs?: number
  epoch?: string
  restart?: boolean
  retainedProxyRevision?: true
  recovery?: { runnerId: string; epoch: string; binding: ManagedBinding | null }
  prepareFingerprint?: string
  startFingerprint?: string
  phase?: 'reserved' | 'claimed' | 'confirmed' | 'retiring'
  nativeId?: string
  startClaimed?: boolean
}

/** Private durable intent; the full candidate survives loss of its coordinator. */
export type OutboundPending = {
  expected: string
  candidate: OutboundSnapshot
  runnerId: string
}

export type OutboundControlRecord = {
  version: 1
  revision: string
  udp?: OutboundUdpMode
  pending?: OutboundPending
  bootstrap?: BootstrapIntent
  bootstrapGeneration?: string
  bootstrapRetirement?: ProtectedBootReceipt
  managed?: {
    runnerId: string
    epoch: string
    binding: ManagedBinding | null
    launch?: ManagedBoot
    pending?: ManagedUpdate
    restoration?: ManagedUpdate
    claim?: string
    rolloutRetry?: string
    retirement?: { evidence: SealedEvidence; terminated: boolean; resolved?: boolean }
    unbindRelease?: { attemptId: string; revision: string }
    udpRelease?: {
      revision: string
      generation: string
      pins?: Partial<Record<'pending' | 'retained', string>>
    }
  }
}
