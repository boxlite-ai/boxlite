/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Injectable, ServiceUnavailableException } from '@nestjs/common'
import { seal, sealingKey, unseal } from '../common/utils/sealed'
import { TypedConfigService } from '../config/typed-config.service'

@Injectable()
export class CiSecretsService {
  constructor(private readonly config: TypedConfigService) {}
  private key(): Buffer {
    return sealingKey(this.config.get('ci.secretEncryptionKey'), 'CI_SECRET_ENCRYPTION_KEY')
  }
  seal(value: string, binding: string): string {
    return seal(this.key(), value, binding)
  }
  open(value: string, binding: string): string {
    try {
      return unseal(this.key(), value, binding)
    } catch {
      throw new ServiceUnavailableException('CI authorization state unavailable; reconnect')
    }
  }
}
