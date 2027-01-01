/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Controller, Get, Optional } from '@nestjs/common'
import { ApiTags, ApiExcludeController } from '@nestjs/swagger'
import { ProxyCredentialCipher } from '../box/outbound-proxy/proxy-credential-cipher'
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
    @Optional() private readonly proxyCipher?: ProxyCredentialCipher,
  ) {}

  @Get('config')
  getConfig() {
    const checkpointsEnabled =
      this.config?.get('checkpoint.enabled') === true && !!this.config?.get('checkpoint.archivePrefix')

    return {
      capabilities: {
        checkpoints_enabled: checkpointsEnabled,
        memory_checkpoints_enabled: checkpointsEnabled && this.config?.get('checkpoint.memoryEnabled') === true,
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
        sync_exec_enabled: true,
        file_upload_chunks_enabled: this.config?.get('fileUploadChunksEnabled') === true,
        outbound_proxy_registry_enabled: !!this.proxyCipher?.keyIds.length,
        idempotency_key_lifetime: REPLAY_LIFETIME,
        idempotency_operations: this.replayPolicy?.operations() ?? [],
        // Mount options are supported on every deployment. The fields stay in
        // the advertised contract so SDK preflight checks keep passing.
        volume_read_only_enabled: true,
        typed_mounts_enabled: true,
        runtime_mounts_enabled: true,
      },
    }
  }
}
