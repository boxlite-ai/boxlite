import { MigrationInterface, QueryRunner } from 'typeorm'
import { addSecretScope, removeSecretScope } from '../secret-permission-scopes'

export class AddSecretReadScope1796169600001 implements MigrationInterface {
  name = 'AddSecretReadScope1796169600001'

  up(runner: QueryRunner): Promise<void> {
    return addSecretScope(runner, 'read:secrets')
  }

  down(runner: QueryRunner): Promise<void> {
    return removeSecretScope(runner, 'read:secrets')
  }
}
