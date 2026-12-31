/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ApiHideProperty, ApiProperty, ApiPropertyOptional, ApiSchema } from '@nestjs/swagger'
import { BoxState } from '../enums/box-state.enum'
import { IsBoolean, IsEnum, IsOptional, IsString } from 'class-validator'
import { IMAGE_PREPARATION_RETRY_AFTER_MS } from '../constants/box-progress.constant'
import { Box } from '../entities/box.entity'
import { memoryGiBOf } from '../utils/memory-allocation'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxClass } from '../enums/box-class.enum'
import { NetworkInfoResponseDto } from './network-info.dto'
import { BoxProgressPhase } from '../enums/box-progress-phase.enum'
import { reportedBoxState } from '../utils/box-state.util'
import { upstreamRefOf } from '../../image/utils/image-ref.util'
import { boxVolumeForPublic } from '../utils/box-volume.util'
import { publicNetworkRateLimit } from '../services/per-box-limits'
import { NetworkRateLimitDto } from './network-rate-limit.dto'

@ApiSchema({ name: 'BoxProgress' })
export class BoxProgressDto {
  @ApiProperty({
    description: 'What this box is waiting on while it is being created',
    enum: BoxProgressPhase,
    enumName: 'BoxProgressPhase',
    example: BoxProgressPhase.PREPARING_IMAGE,
  })
  @IsEnum(BoxProgressPhase)
  phase: BoxProgressPhase

  @ApiProperty({
    description: 'Suggested wait before asking about this box again, in milliseconds. A hint, not a deadline',
    example: IMAGE_PREPARATION_RETRY_AFTER_MS,
  })
  retryAfterMs: number
}

/**
 * The filestore reference of a box volume. `instance` is the logical name the
 * Volume row persists; `server`/`export` are what the API resolves from GCP at
 * dispatch time. The address travels only inside internal dispatch and persisted
 * volume metadata. Public responses expose only `instance`; every dispatch
 * discovers the current address.
 */
@ApiSchema({ name: 'BoxVolumeFilestoreRef' })
export class BoxVolumeFilestoreRef {
  @ApiProperty({
    description: 'Filestore instance logical name selected from the API configuration',
    example: 'boxlite-dev-shared',
  })
  instance: string

  @ApiHideProperty()
  server: string

  @ApiHideProperty()
  export: string
}

@ApiSchema({ name: 'BoxVolume' })
export class BoxVolume {
  /**
   * The volume's server-assigned id. Filestore volumes are Volume rows like
   * any other and carry an id the same way.
   */
  @ApiProperty({
    description: 'The ID of the volume (bucket-backed or Filestore-backed)',
    example: 'volume123',
  })
  @IsString()
  volumeId: string

  @ApiProperty({
    description: 'The mount path for the volume',
    example: '/data',
  })
  @IsString()
  mountPath: string

  /**
   * Filestore-only. Present on a box volume whose Volume row carries an
   * `instance`; absent for bucket-backed volumes.
   */
  @ApiPropertyOptional({
    description: 'The Filestore instance reference; absent for bucket-backed volumes',
    type: BoxVolumeFilestoreRef,
  })
  filestore?: BoxVolumeFilestoreRef

  @ApiPropertyOptional({
    description:
      'Optional relative subdirectory within the volume. Cloud read-write mounts create a missing subpath; cloud read-only mounts fail without creating it. When omitted, the entire volume is mounted.',
    example: 'users/alice',
  })
  @IsOptional()
  @IsString()
  subpath?: string

  @ApiPropertyOptional({
    description:
      'Mount this Box read-only. The mount is enforced by the runtime, not only by the guest mount flags. Defaults to false.',
    example: false,
  })
  @IsOptional()
  @IsBoolean()
  readOnly?: boolean
}

@ApiSchema({ name: 'BoxSecret' })
export class BoxSecret {
  @ApiProperty({
    description: 'Human-readable secret name',
    example: 'openai',
  })
  name: string

  @ApiProperty({
    description: 'Real secret value. Never enters the guest VM.',
    example: 'sk-...',
  })
  value?: string

  /** Internal reference; present instead of value after Secret Server transfer. */
  secretId?: string

  @ApiProperty({
    description: 'Hosts where this secret is injected. Required for new boxes, at least one host.',
    example: ['api.openai.com'],
    isArray: true,
    type: String,
  })
  hosts: string[]

  @ApiPropertyOptional({
    description:
      'Dummy value for the guest environment; the proxy never parses it. Defaults to `<BOXLITE_SECRET:{name}>` when omitted.',
    example: '<BOXLITE_SECRET:openai>',
  })
  placeholder?: string

  @ApiProperty({
    type: 'object',
    additionalProperties: { type: 'string' },
    description: 'Required non-empty header templates containing exactly one {value}.',
  })
  headers: Record<string, string>
}

/** What a conversion reads from outside the box row. See {@link BoxDto.fromBox}. */
export type BoxDtoReads = {
  lastActivityAt?: Date | null
  exitCode?: number
  preparingImage?: boolean
}

@ApiSchema({ name: 'Box' })
export class BoxDto {
  @ApiProperty({
    description: 'The public 12-character Box ID',
    example: 'aB3cD4eF5gH6',
  })
  id: string

  @ApiProperty({
    description: 'The organization ID of the box',
    example: 'organization123',
  })
  organizationId: string

  @ApiProperty({
    description: 'The name of the box',
    example: 'MyBox',
  })
  name: string

  @ApiProperty({
    description: 'The user associated with the project',
    example: 'boxlite',
  })
  user: string

  @ApiProperty({
    description: 'Environment variables for the box',
    type: 'object',
    additionalProperties: { type: 'string' },
    example: { NODE_ENV: 'production' },
  })
  env: Record<string, string>

  @ApiProperty({
    description: 'Labels for the box',
    type: 'object',
    additionalProperties: { type: 'string' },
    example: { 'boxlite.io/public': 'true' },
  })
  labels: { [key: string]: string }

  // Always sent, but optional in the schema: the generated Go client rejects a
  // response missing a required field, and a runner on the new client still
  // reads boxes from the previous API during a rolling deploy.
  @ApiPropertyOptional({
    description: 'The network policy in both directions',
    type: NetworkInfoResponseDto,
  })
  network?: NetworkInfoResponseDto

  @ApiPropertyOptional({
    description: 'The bandwidth limits in effect; omitted when the Box has no outbound network or is unlimited',
    type: NetworkRateLimitDto,
  })
  networkRateLimit?: NetworkRateLimitDto

  @ApiProperty({
    description: 'The target environment for the box',
    example: 'local',
  })
  target: string

  @ApiPropertyOptional({
    description: 'The image used for the box',
    example: 'boxlite/base',
    required: false,
  })
  @IsOptional()
  image?: string

  @ApiPropertyOptional({
    description: 'Saved ENTRYPOINT override on organization Box detail reads. Empty means no override.',
    type: [String],
    readOnly: true,
  })
  entrypoint?: string[]

  @ApiPropertyOptional({
    description: 'Saved CMD override on organization Box detail reads. Empty means no override.',
    type: [String],
    readOnly: true,
  })
  cmd?: string[]

  @ApiProperty({
    description: 'The CPU quota for the box',
    example: 2,
  })
  cpu: number

  @ApiProperty({
    description: 'The GPU quota for the box',
    example: 0,
  })
  gpu: number

  @ApiProperty({
    description: 'The memory quota for the box',
    example: 4,
  })
  memory: number

  @ApiProperty({
    description: 'The disk quota for the box',
    example: 10,
  })
  disk: number

  @ApiPropertyOptional({
    description: 'Persisted guest privilege mode; absent when an older server does not report it',
  })
  privileged?: boolean

  @ApiPropertyOptional({
    description: 'The state of the box',
    enum: BoxState,
    enumName: 'BoxState',
    example: Object.values(BoxState)[0],
    required: false,
  })
  @IsEnum(BoxState)
  @IsOptional()
  state?: BoxState

  @ApiPropertyOptional({
    description: 'The desired state of the box',
    enum: BoxDesiredState,
    enumName: 'BoxDesiredState',
    example: Object.values(BoxDesiredState)[0],
    required: false,
  })
  @IsEnum(BoxDesiredState)
  @IsOptional()
  desiredState?: BoxDesiredState

  @ApiPropertyOptional({
    description: 'The error reason of the box',
    example: 'The box is not running',
    required: false,
  })
  @IsOptional()
  errorReason?: string

  @ApiPropertyOptional({
    description: 'Whether the box error is recoverable.',
    example: true,
    required: false,
  })
  @IsOptional()
  recoverable?: boolean

  @ApiPropertyOptional({
    description: 'Auto-stop interval in seconds (0 means disabled)',
    example: 900,
    type: 'integer',
    required: false,
  })
  @IsOptional()
  autoStop?: number

  @ApiPropertyOptional({
    description: 'Auto-delete interval in seconds (0 means disabled)',
    example: 604800,
    type: 'integer',
    required: false,
  })
  @IsOptional()
  autoDelete?: number

  @ApiPropertyOptional({
    description: 'Whether the box should be automatically resumed on proxy access',
    example: true,
    required: false,
  })
  @IsOptional()
  autoResume?: boolean

  @ApiPropertyOptional({
    description: 'Array of volumes attached to the box',
    type: [BoxVolume],
    required: false,
  })
  @IsOptional()
  volumes?: BoxVolume[]

  @ApiPropertyOptional({
    description: 'The creation timestamp of the box',
    example: '2024-10-01T12:00:00Z',
    required: false,
  })
  @IsOptional()
  createdAt?: string

  @ApiPropertyOptional({
    description: 'The last update timestamp of the box',
    example: '2024-10-01T12:00:00Z',
    required: false,
  })
  @IsOptional()
  updatedAt?: string

  @ApiPropertyOptional({
    description:
      'The timestamp of the last recorded activity on the box, absent when no activity has been recorded yet',
    example: '2024-10-01T12:00:00Z',
    required: false,
  })
  @IsOptional()
  lastActivityAt?: string

  @ApiPropertyOptional({
    description:
      "How the box's main command ended, present once the box has stopped and the runtime " +
      'recorded it: its own code when it exited, or `128 + n` when a signal ended it. Stopping ' +
      'a box signals that command, so a stop is recorded here too. `0` is a real value, so a ' +
      'client must tell the missing field from a zero one. Only reading a single box carries ' +
      'it: this schema is shared with the box list and with the ' +
      'replies that change a box, which leave it out whether or not one was recorded.',
    example: 137,
    type: 'integer',
    required: false,
  })
  @IsOptional()
  exitCode?: number

  @ApiPropertyOptional({
    description: 'The class of the box',
    enum: BoxClass,
    example: Object.values(BoxClass)[0],
    required: false,
    deprecated: true,
  })
  @IsEnum(BoxClass)
  @IsOptional()
  class?: BoxClass

  @ApiPropertyOptional({
    description: 'The version of the daemon running in the box',
    example: '1.0.0',
    required: false,
  })
  @IsOptional()
  daemonVersion?: string

  @ApiPropertyOptional({
    description: 'The runner ID of the box',
    example: 'runner123',
    required: false,
  })
  @IsOptional()
  runnerId?: string

  @ApiPropertyOptional({
    description:
      'What a box still being created is waiting on. Absent once it has started, and absent while it is being created from an image that has already been pulled',
    type: BoxProgressDto,
    required: false,
  })
  @IsOptional()
  progress?: BoxProgressDto

  // `lastActivityAt` is passed in rather than read off the entity: the freshest
  // value lives in the activity service's Redis buffer, and the entity's
  // same-named relation is a `BoxLastActivity` row that read paths do not join.
  // It is reported raw, without the auto-stop sweeper's fallback to
  // `updatedAt` — that fallback is a stop policy, not recorded activity.
  // `exitCode` arrives the same way for the same reason: the control plane
  // does not store it. It is read from the runner that owns the box, and an
  // unreadable one degrades to absent.
  //
  // `preparingImage` too: answering it needs the organization's catalog, which
  // is a query, and a DTO mapper is not where a query belongs. The caller
  // decides whether it is worth asking — for a box that has already started it
  // is not.
  //
  // The three arrive as one object because each is optional: as trailing
  // positional arguments, a caller wanting only the last spells the others as
  // `undefined`, and two of them are one slip from trading places.
  static fromBox(box: Box, reads: BoxDtoReads = {}): BoxDto {
    const { lastActivityAt, exitCode, preparingImage = false } = reads
    // Read once: the state this payload reports and the state the progress
    // field is gated on are the same claim, and deriving it twice is what
    // would let them drift.
    const state = reportedBoxState(box)
    // Only the applied bandwidth is public; bursts and Phase 2 protection stay platform-only.
    const networkRateLimit = publicNetworkRateLimit(box.networkRateLimit?.effective)

    return {
      id: box.id,
      organizationId: box.organizationId,
      name: box.name,
      target: box.region,
      // The upstream ref the tenant asked for, not the registry proxy ref its
      // runner pulls: a caller that creates a box from what it read back has
      // to be handed something admission accepts.
      image: box.image && upstreamRefOf(box.image),
      user: box.osUser,
      env: box.env,
      cpu: box.cpu,
      gpu: box.gpu,
      memory: memoryGiBOf(box),
      disk: box.disk,
      privileged: box.privileged,
      network: NetworkInfoResponseDto.fromBox(box),
      ...(networkRateLimit && { networkRateLimit }),
      labels: box.labels,
      volumes: box.volumes?.map(boxVolumeForPublic),
      state,
      desiredState: box.desiredState,
      errorReason: box.errorReason,
      recoverable: box.recoverable,
      // Absent, never null: the runner read yields a number or nothing, and
      // that is what the generated clients type against. `0` is a real exit
      // code, so this passes the value through rather than testing it.
      exitCode,
      autoStop: box.autoStop,
      autoDelete: box.autoDelete,
      autoResume: box.autoResume,
      class: box.class,
      createdAt: box.createdAt ? new Date(box.createdAt).toISOString() : undefined,
      updatedAt: box.updatedAt ? new Date(box.updatedAt).toISOString() : undefined,
      lastActivityAt: lastActivityAt ? new Date(lastActivityAt).toISOString() : undefined,
      daemonVersion: box.daemonVersion,
      runnerId: box.runnerId,
      // Only while the box reads as being created. A started box is not
      // waiting on anything, so reporting what it once waited on would be a
      // field that never clears.
      ...(preparingImage && state === BoxState.CREATING
        ? {
            progress: {
              phase: BoxProgressPhase.PREPARING_IMAGE,
              retryAfterMs: IMAGE_PREPARATION_RETRY_AFTER_MS,
            },
          }
        : {}),
    }
  }
}
