/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Controller, Get, Header, Optional } from '@nestjs/common'
import { ConfigService } from '@nestjs/config'
import { ApiTags, ApiExcludeController } from '@nestjs/swagger'
import { TypedConfigService } from '../config/typed-config.service'
import { isVolumeStorageConfigured } from '../box/stores/volume-bucket.store'
import { REPLAY_LIFETIME, RequestReplayPolicy } from './request-replay-policy'

// Spec-first surface: the contract is openapi/box.openapi.yaml.
@ApiExcludeController()
@ApiTags('BoxLite REST')
@Controller('v1')
export class BoxliteConfigController {
  constructor(
    @Optional() private readonly config?: TypedConfigService,
    @Optional() private readonly replayPolicy?: RequestReplayPolicy,
  ) {}

  @Get('config')
  @Header('X-BoxLite-Protected-Job-Protocol', 'v1')
  getConfig() {
    return {
      capabilities: {
        checkpoints_enabled:
          this.config?.get('checkpoint.enabled') === true && !!this.config?.get('checkpoint.archivePrefix'),
        memory_checkpoints_enabled: false,
        object_storage_enabled: this.config ? isVolumeStorageConfigured(this.config) : false,
        filestore_enabled:
          this.config?.get('volume.filestoreSupported') !== false &&
          (this.config?.getOrThrow('volume.filestoreInstances').instances.length ?? 0) > 0,
        privileged_enabled: true,
        snapshots_enabled: false,
        clone_enabled: false,
        export_enabled: false,
        import_enabled: false,
        inbound_update_enabled: true,
        private_tunnels_enabled: true,
        exec_user_enabled: true,
        idempotency_key_lifetime: REPLAY_LIFETIME,
        idempotency_operations: this.replayPolicy?.operations() ?? [],
        outbound_proxy_registry_enabled: process.env.OUTBOUND_PROXY_REGISTRY_ENABLED === 'true',
      },
    }
  }
}
