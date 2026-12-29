import { MigrationInterface, QueryRunner } from 'typeorm'
import { addResourceScope, removeResourceScope } from '../resource-permission-scopes'

export class AddSecretReadScope1796169600001 implements MigrationInterface {
  name = 'AddSecretReadScope1796169600001'

  up(runner: QueryRunner): Promise<void> {
    return addResourceScope(runner, 'read:secrets')
  }

  down(runner: QueryRunner): Promise<void> {
    return removeResourceScope(runner, 'read:secrets')
  }
}
