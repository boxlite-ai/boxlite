import type { DeployedResource } from '../../../src/components.ts'

export const B2000_MACHINE = 'n4d-standard-96'

/** A recorded disk also reserves its slot's zone when VM creation is retried. */
export function runnerZonesFromState({ app, stage, region, fleet, defaultZone, resources }: {
  app: string
  stage: string
  region: string
  fleet: readonly { resourceName: string }[]
  defaultZone: string
  resources: readonly DeployedResource[]
}): Map<string, string> {
  function check(zone: unknown): string {
    if (typeof zone !== 'string' || !/^[a-z]+-[a-z]+[0-9]+-[a-z]$/.test(zone) || zone.slice(0, -2) !== region) {
      throw new Error(`Expected a runner zone in ${region}, got ${String(zone)}`)
    }
    return zone
  }
  check(defaultZone)
  const byUrn = new Map<string, string>()
  for (const { resourceName } of fleet) {
    const prefix = `urn:pulumi:${stage}::${app}::gcp:compute/`
    byUrn.set(`${prefix}instance:Instance::${resourceName}`, resourceName)
    byUrn.set(`${prefix}disk:Disk::${resourceName.replace('Runner', 'RunnerData')}`, resourceName)
  }
  const zones = new Map<string, string>()
  const runnerUrn = `urn:pulumi:${stage}::${app}::gcp:compute/instance:Instance::Runner`
  for (const resource of resources) {
    if (resource.delete) continue
    // GCE ignores machineType changes on existing runners. Do not benchmark the old host.
    if (stage === 'stage') {
      if (resource.urn.startsWith(`${runnerUrn}-runner-`)) {
        throw new Error('B2000 needs a single runner; existing extra runners must be handled separately')
      }
      if (resource.urn === runnerUrn && resource.inputs?.machineType !== B2000_MACHINE) {
        throw new Error(`B2000 needs ${B2000_MACHINE}; recorded runner is ${resource.inputs?.machineType ?? 'unknown'}`)
      }
    }
    const slot = byUrn.get(resource.urn)
    if (!slot) continue
    const zone = check(resource.inputs?.zone)
    if (zones.has(slot) && zones.get(slot) !== zone) throw new Error(`Conflicting recorded zones for ${slot}`)
    zones.set(slot, zone)
  }
  for (const { resourceName } of fleet) {
    if (!zones.has(resourceName)) zones.set(resourceName, defaultZone)
  }
  return zones
}

/** Only the zone recorded for the former fleet assignment may adopt its URN. */
export function legacyFleetZoneFromState(app: string, stage: string, resources: readonly DeployedResource[]) {
  const urn = `urn:pulumi:${stage}::${app}::gcp:osconfig/osPolicyAssignment:OsPolicyAssignment::RunnerBinaryFleet`
  const legacy = resources.find(resource => resource.urn === urn && !resource.delete)
  if (!legacy) return undefined
  const zone = legacy.inputs?.location
  if (!zone) throw new Error(`Missing recorded location for ${urn}`)
  if (resources.some(resource => resource.urn === `${urn}-${zone}` && !resource.delete)) {
    throw new Error(`Conflicting fleet assignment identities in ${zone}`)
  }
  return zone
}
