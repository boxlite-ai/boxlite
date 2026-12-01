import { MigrationInterface, QueryRunner } from 'typeorm'
import { addSecretScope, removeSecretScope } from '../secret-permission-scopes'

export class AddSecretScope1795996800000 implements MigrationInterface {
  name = 'AddSecretScope1795996800000'

  up(runner: QueryRunner): Promise<void> {
    return addSecretScope(runner, 'write:secrets')
  }

  down(runner: QueryRunner): Promise<void> {
    return removeSecretScope(runner, 'write:secrets')
  }
}
