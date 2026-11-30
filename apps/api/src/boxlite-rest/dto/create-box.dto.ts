/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException, Logger } from '@nestjs/common'
import { Transform, Type, plainToInstance } from 'class-transformer'
import { isIPv6 } from 'node:net'
import { domainToASCII } from 'node:url'
import {
  ArrayMaxSize,
  ArrayNotEmpty,
  IsDefined,
  IsNotEmpty,
  IsOptional,
  IsString,
  IsNumber,
  IsInt,
  IsBoolean,
  IsObject,
  IsArray,
  Min,
  IsIn,
  MaxLength,
  MinLength,
  Validate,
  ValidateIf,
  ValidateNested,
  ValidatorConstraint,
  ValidatorConstraintInterface,
  ValidationArguments,
} from 'class-validator'
import { CpuAllocation } from '../../box/utils/cpu-allocation'
import {
  DISABLED_OUTBOUND_RULES_ERROR,
  hasDisabledOutboundRules,
  isValidNetworkAllowEntry,
  MAX_NETWORK_ALLOW_LIST_ENTRIES,
} from '../../box/utils/network-validation.util'

const logger = new Logger('CreateBoxDto')

export class AdvancedBoxOptionsDto {
  @ValidateIf((_, value) => value !== undefined)
  @IsBoolean()
  privileged?: boolean

  @ValidateIf((_, value) => value !== undefined)
  @IsIn([undefined], { message: 'capability policies are not supported for cloud boxes' })
  capabilities?: never
}

@ValidatorConstraint({ name: 'oneMountRequestShape', async: false })
class OneMountRequestShapeConstraint implements ValidatorConstraintInterface {
  validate(_value: unknown, args: ValidationArguments): boolean {
    const request = args.object as { volumes?: unknown[]; mounts?: unknown[] }
    return !(request.volumes?.length && request.mounts?.length)
  }

  defaultMessage(): string {
    return 'volumes and mounts must not both contain entries in one request'
  }
}

@ValidatorConstraint({ name: 'isNetworkAllowEntry', async: false })
class IsNetworkAllowEntryConstraint implements ValidatorConstraintInterface {
  validate(value: unknown): boolean {
    return typeof value === 'string' && isValidNetworkAllowEntry(value)
  }

  defaultMessage(): string {
    return 'each allow_net entry must be an IPv4 address, IPv4 CIDR, hostname, or wildcard hostname'
  }
}

@ValidatorConstraint({ name: 'isOutboundPolicyCombination', async: false })
class IsOutboundPolicyCombinationConstraint implements ValidatorConstraintInterface {
  validate(allowNet: unknown, args: ValidationArguments): boolean {
    return !hasDisabledOutboundRules((args.object as OutboundNetworkSpecDto).mode, allowNet)
  }

  defaultMessage(): string {
    return DISABLED_OUTBOUND_RULES_ERROR
  }
}

export class OutboundNetworkSpecDto {
  @IsIn(['enabled', 'disabled'])
  mode: 'enabled' | 'disabled'

  @IsOptional()
  @IsArray()
  @ArrayMaxSize(MAX_NETWORK_ALLOW_LIST_ENTRIES)
  @IsString({ each: true })
  @Validate(IsNetworkAllowEntryConstraint, { each: true })
  @Validate(IsOutboundPolicyCombinationConstraint)
  allow_net?: string[]
}

export class CompleteCreateOutboundSpecDto {
  @IsIn(['enabled', 'disabled'])
  mode: 'enabled' | 'disabled'

  @ValidateIf((_, value) => value !== undefined)
  @IsArray()
  @ArrayMaxSize(64)
  @IsString({ each: true })
  @Validate(IsOutboundPolicyCombinationConstraint)
  allow_net?: string[]

  @ValidateIf((_, value) => value !== undefined)
  @IsArray()
  @ArrayMaxSize(64)
  @IsString({ each: true })
  deny_net?: string[]
}

function usesCompleteCreateOutbound(outbound: unknown): boolean {
  if (!outbound || typeof outbound !== 'object' || Array.isArray(outbound)) return false
  if (Object.prototype.hasOwnProperty.call(outbound, 'deny_net')) return true
  const { allow_net } = outbound as { allow_net?: unknown }
  return (
    Array.isArray(allow_net) &&
    (allow_net.length > MAX_NETWORK_ALLOW_LIST_ENTRIES ||
      allow_net.some((entry) => typeof entry === 'string' && usesCompleteOutboundRule(entry)))
  )
}

function usesCompleteOutboundRule(entry: string): boolean {
  const rule = entry.trim()
  if (/:\d+$/.test(rule)) return true
  const [address] = rule.split('/', 1)
  // The complete parser normalizes mapped literals to IPv4, including mapped CIDRs.
  return isIPv6(address) && /^\[::ffff:[\da-f]{1,4}:[\da-f]{1,4}\]$/.test(domainToASCII(`[${address}]`))
}

// Rejects any non-empty inbound allowlist: no layer enforces it yet (the
// proxy gates purely on mode), so accepting one would hand the caller a
// box that is fully open while they believe it is restricted. Lift this
// once inbound allowlist enforcement lands.
@ValidatorConstraint({ name: 'isUnsupportedInboundAllowNet', async: false })
class IsUnsupportedInboundAllowNetConstraint implements ValidatorConstraintInterface {
  validate(value: unknown): boolean {
    return value === undefined || (Array.isArray(value) && value.length === 0)
  }

  defaultMessage(): string {
    return 'inbound.allow_net is not supported yet; remove it (inbound access is controlled by mode only)'
  }
}

// Aligned field-for-field with OutboundNetworkSpecDto: mode="enabled" means
// services the box exposes are reachable through the proxy under each
// tunnel's access policy (public: no sign-in; private: token or membership);
// mode="disabled" makes them unreachable through the proxy, even with a
// credential. allow_net exists for wire-shape symmetry but is rejected when
// non-empty until enforcement exists.
export class InboundNetworkSpecDto {
  @IsIn(['enabled', 'disabled'])
  mode: 'enabled' | 'disabled'

  @IsOptional()
  @Validate(IsUnsupportedInboundAllowNetConstraint)
  allow_net?: string[]
}

export class NetworkSpecDto {
  @IsOptional()
  @IsObject()
  @ValidateNested()
  @Type(({ object }) =>
    usesCompleteCreateOutbound(object?.outbound) ? CompleteCreateOutboundSpecDto : OutboundNetworkSpecDto,
  )
  outbound?: OutboundNetworkSpecDto | CompleteCreateOutboundSpecDto

  @IsOptional()
  @IsObject()
  @ValidateNested()
  @Type(() => InboundNetworkSpecDto)
  inbound?: InboundNetworkSpecDto
}

// Deprecated legacy wire shape, predating the outbound/inbound split:
// `{ mode, allow_net }` at the top level of `network`, instead of nested
// under `outbound`. Still accepted so already-deployed callers keep
// working; normalized into the nested shape here and logged so callers can
// be tracked down and migrated. Mixing legacy and nested fields in the same
// request is rejected outright — there's no sane precedence to guess
// between them.
function normalizeNetworkShape(value: unknown): NetworkSpecDto | unknown {
  // `network: []` used to slip through: before `@IsObject()` was added here,
  // `@ValidateNested()` treated an array as a list to validate element-wise,
  // so an empty one passed and behaved exactly like omitting `network`. Keep
  // that verdict by mapping it to absent. A non-empty array still falls
  // through to `@IsObject()` and is rejected, as it was before.
  if (Array.isArray(value)) {
    return value.length === 0 ? undefined : value
  }
  if (value === undefined || value === null || typeof value !== 'object') {
    return value
  }
  const network = value as Record<string, unknown>
  const hasLegacyField = 'mode' in network || 'allow_net' in network
  const hasNestedField = 'outbound' in network || 'inbound' in network

  if (hasLegacyField && hasNestedField) {
    throw new BadRequestException('network must not mix legacy top-level fields with nested outbound/inbound fields')
  }
  if (!hasLegacyField) {
    return plainToInstance(NetworkSpecDto, network)
  }

  logger.warn(
    'Deprecated: network.{mode,allow_net} — use network.{outbound,inbound}. Support for the flat shape will be removed in a future release.',
  )

  const { mode, allow_net, ...rest } = network
  // allow_net alone (no explicit mode) implies enabled, matching outbound's
  // existing default — an allowlist with nothing to enable would be inert.
  const outbound = mode !== undefined || allow_net !== undefined ? { mode: mode ?? 'enabled', allow_net } : undefined
  const normalized = plainToInstance(NetworkSpecDto, rest)
  if (outbound) normalized.outbound = plainToInstance(OutboundNetworkSpecDto, outbound)
  return normalized
}

/**
 * A host path reaching this API is always a mistake, not a mount: the path
 * would name the *server's* filesystem, not the caller's, and this API mounts
 * managed volumes only. Recognised by the same first-character rule the CLI
 * classifies `-v` sources with, so the two agree on what a path looks like.
 */
const HOST_PATH_SELECTOR = /^(\.|\/|~|\\\\|[a-zA-Z]:[\\/])/

@ValidatorConstraint({ name: 'isNotHostPath', async: false })
class IsNotHostPathConstraint implements ValidatorConstraintInterface {
  validate(value: unknown): boolean {
    return typeof value !== 'string' || !HOST_PATH_SELECTOR.test(value)
  }

  defaultMessage(): string {
    return 'host bind mounts are not supported by this API; managed_volume takes a ' + 'volume id or name, not a path'
  }
}

export class VolumeSpecDto {
  /**
   * The volume's server-assigned id or its name - the server resolves either.
   * This includes Filestore volumes: they are Volume rows like any other
   * (their `instance` column names the NFS instance holding the data
   * directory), and they are referenced exactly like bucket-backed ones.
   *
   * IsNotEmpty (not just IsString) so an explicit `managed_volume: ''` is a
   * validation error on its own rather than reaching the mapper as a lookup
   * that can never match.
   */
  @IsString()
  @IsNotEmpty()
  @Validate(IsNotHostPathConstraint)
  managed_volume: string

  @IsString()
  guest_path: string

  @ValidateIf((_, value) => value !== undefined)
  @IsBoolean()
  read_only?: boolean
}

export class MountSpecDto {
  @IsIn(['volume'])
  type: 'volume'

  @IsString()
  @IsNotEmpty()
  @Validate(IsNotHostPathConstraint)
  source: string

  @IsString()
  @IsNotEmpty()
  target: string

  @ValidateIf((_, value) => value !== undefined)
  @IsBoolean()
  read_only?: boolean

  @ValidateIf((_, value) => value !== undefined)
  @IsString()
  @IsNotEmpty({ message: 'sub_path must be omitted for a whole-volume mount' })
  sub_path?: string
}

export class NamedSecretDto {
  @IsString()
  @IsNotEmpty()
  secret: string
}

export class SecretSpecDto {
  @IsString()
  @IsNotEmpty()
  name: string

  @IsString()
  @IsNotEmpty()
  value: string

  @IsDefined()
  @IsArray()
  @ArrayNotEmpty()
  @IsString({ each: true })
  @IsNotEmpty({ each: true })
  hosts: string[]

  @IsOptional()
  @IsString()
  placeholder?: string

  @IsDefined()
  @IsObject()
  headers: Record<string, string>
}

export class CreateBoxDto {
  @IsOptional()
  @IsString()
  name?: string

  @IsOptional()
  @IsString()
  image?: string

  // Selects a managed checkpoint, by id or name, as the source of the box
  // instead of an image. The box inherits the checkpoint's saved settings, so
  // the controller refuses every other field except `name`.
  @ValidateIf((_, value) => value !== undefined)
  @IsString()
  @MinLength(1)
  @MaxLength(128)
  checkpoint_id?: string

  @IsOptional()
  @CpuAllocation()
  cpus?: number

  @IsOptional()
  @IsNumber()
  @IsInt()
  @Min(128)
  memory_mib?: number

  @IsOptional()
  @IsNumber()
  @IsInt()
  @Min(1)
  disk_size_gb?: number

  @IsOptional()
  @IsString()
  working_dir?: string

  @IsOptional()
  @IsObject()
  env?: Record<string, string>

  @IsOptional()
  @IsArray()
  entrypoint?: string[]

  @IsOptional()
  @IsArray()
  cmd?: string[]

  @IsOptional()
  @IsString()
  user?: string

  // Accepted and ignored, deliberately. Cloud boxes always outlive the request
  // that created them: the runner hardcodes WithDetach(true) and must, since a
  // box tied to the runner process would vanish on every runner restart.
  //
  // Rejecting `false` looks right and is not: CreateBoxRequest::from_options
  // sends `detach` unconditionally (src/boxlite/src/rest/types.rs) and
  // BoxOptions::detach defaults to false, so the Rust core — and every SDK and
  // the CLI riding it — puts `"detach": false` on every create that did not
  // pass `-d`. There is no way to tell that apart from a caller who asked for
  // it, so refusing it would 400 the default first-party path.
  @IsOptional()
  @IsBoolean()
  detach?: boolean

  @IsOptional()
  @IsNumber()
  @Min(0)
  auto_stop?: number

  @IsOptional()
  @IsNumber()
  @Min(0)
  auto_delete?: number

  @IsOptional()
  @IsBoolean()
  auto_resume?: boolean

  @IsOptional()
  @IsObject()
  @Transform(({ value }) => normalizeNetworkShape(value))
  @ValidateNested()
  network?: NetworkSpecDto

  @IsOptional()
  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => VolumeSpecDto)
  volumes?: VolumeSpecDto[]

  @IsOptional()
  @IsArray()
  @ValidateNested({ each: true })
  @Validate(OneMountRequestShapeConstraint)
  @Type(() => MountSpecDto)
  mounts?: MountSpecDto[]

  @IsOptional()
  @IsArray()
  @ValidateNested({ each: true })
  @Transform(
    ({ value }) =>
      Array.isArray(value)
        ? value.map((item) =>
            item && typeof item === 'object' && 'secret' in item
              ? plainToInstance(NamedSecretDto, item)
              : plainToInstance(SecretSpecDto, item),
          )
        : value,
    { toClassOnly: true },
  )
  secrets?: (SecretSpecDto | NamedSecretDto)[]

  // The remaining CreateBoxRequest fields this server does not implement.
  // Without these, whitelisting reports them as a bare "property X should not
  // exist", which tells a caller nothing about why or what to do instead.
  //
  // Host port publication. Absent from the spec by design and refused by the
  // Rust preflight before it ever reaches the wire, so no in-repo client sends
  // it — but a raw HTTP caller can, and whitelisting alone would answer with a
  // bare "property ports should not exist". Mirror the guidance
  // BoxOptions::sanitize_remote gives instead.
  @ValidateIf((_, value) => value !== undefined)
  @IsIn([undefined], {
    message: 'host port publication is local-only; use the box network tunnel endpoint to reach a guest service',
  })
  ports?: never

  // A PTY for the box's main command. The runner offers one for executions
  // only (StartExecution's tty flag), never for the container's init, and the
  // Go SDK has no WithTTY to carry it. `false` is a no-op so the flag can be
  // sent unconditionally. Lift this once the runner can start an init on a
  // terminal.
  @ValidateIf((_, value) => value !== undefined)
  @IsIn([false], {
    message: 'tty is not supported for cloud boxes; request a tty on the execution instead',
  })
  tty?: false

  // A path on the server's own filesystem. Meaningful for a single-tenant
  // `boxlite serve`, never for a shared control plane.
  @ValidateIf((_, value) => value !== undefined)
  @IsIn([undefined], {
    message: 'rootfs_path is local-only; use image instead',
  })
  rootfs_path?: never

  // Only guest privilege is configurable. Host sandbox policy remains local.
  @ValidateIf((_, value) => value !== undefined)
  @IsObject()
  @ValidateNested()
  @Type(() => AdvancedBoxOptionsDto)
  advanced?: AdvancedBoxOptionsDto
}
