// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  FilestoreConfigurationError,
  parseFilestoreInstances as parsePlacement,
  type FilestoreInstanceConfig as GcpFilestoreInstance,
} from '../../../shared/filestore-instances'

export { FILESTORE_INSTANCE_NAME_PATTERN } from '../../../shared/filestore-instances'
export type FilestoreInstanceConfig = GcpFilestoreInstance | { instance: 'local-ganesha'; local: true }

export interface FilestoreInstancesConfig {
  instances: FilestoreInstanceConfig[]
}

export function parseFilestoreInstances(env: NodeJS.ProcessEnv = process.env): FilestoreInstancesConfig {
  const instances = parsePlacement(env)
  const mock = env.FILESTORE_LOCAL_MOCK?.trim()
  if (!mock || mock === 'false') return { instances }
  if (mock !== 'true') throw new FilestoreConfigurationError('FILESTORE_LOCAL_MOCK must be true or false')
  if (env.NODE_ENV !== 'development' && env.NODE_ENV !== 'test') {
    throw new FilestoreConfigurationError('FILESTORE_LOCAL_MOCK requires NODE_ENV=development or test')
  }
  if (instances.length) {
    throw new FilestoreConfigurationError('FILESTORE_LOCAL_MOCK cannot be combined with FILESTORE_INSTANCES')
  }
  return { instances: [{ instance: 'local-ganesha', local: true }] }
}
