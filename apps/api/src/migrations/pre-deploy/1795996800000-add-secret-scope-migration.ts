import { MigrationInterface, QueryRunner } from 'typeorm'
import { addResourceScope, removeResourceScope } from '../resource-permission-scopes'

export class AddSecretScope1795996800000 implements MigrationInterface {
  name = 'AddSecretScope1795996800000'

  up(runner: QueryRunner): Promise<void> {
    return addResourceScope(runner, 'write:secrets')
  }

  down(runner: QueryRunner): Promise<void> {
    return removeResourceScope(runner, 'write:secrets')
  }
}
