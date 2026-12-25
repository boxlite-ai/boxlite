import { MigrationInterface, QueryRunner } from 'typeorm'
import { addResourceScope, removeResourceScope } from '../resource-permission-scopes'

export class AddProxyReadScope1797379200001 implements MigrationInterface {
  up(runner: QueryRunner): Promise<void> {
    return addResourceScope(runner, 'read:proxies')
  }

  down(runner: QueryRunner): Promise<void> {
    return removeResourceScope(runner, 'read:proxies')
  }
}
