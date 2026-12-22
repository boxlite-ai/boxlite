// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { GetObjectCommand, PutObjectCommand, S3Client } from '@aws-sdk/client-s3'
import { Storage } from '@google-cloud/storage'
import { runnerArtifactsBucket } from 'mdeploy/runner-binary'
import { loadConfig } from 'mstage/config'
import { resolveHome } from 'mstage/home'
import { resolveScope } from 'mstage/scope'

export interface BrandingArchive {
  read(key: string): Promise<string>
  create(key: string, data: string): Promise<void>
}

// Use the private state bucket on GCP. AWS restricts state to SST keys,
// so use the stage's private artifact bucket outside the Runner prefix.
export async function openArchive(stage: string): Promise<BrandingArchive> {
  const config = loadConfig()
  const scope = resolveScope({ options: { stage }, config, environment: process.env })
  const home = await resolveHome({ scope })
  const { identity } = home
  if (identity.home === 'aws') {
    const { tenant: accountId } = await identity.whoami()
    if (!accountId || !/^\d{12}$/.test(accountId)) throw new Error('Invalid deployment account')
    const Bucket = runnerArtifactsBucket({ app: config.app, stage, accountId })
    const s3 = new S3Client({ region: scope.region, credentials: identity.credentials })
    return {
      async read(Key) {
        const result = await s3.send(new GetObjectCommand({ Bucket, Key }))
        if (!result.Body) throw new Error('Empty branding archive')
        return result.Body.transformToString()
      },
      async create(Key, Body) {
        await s3.send(new PutObjectCommand({ Bucket, Key, Body, IfNoneMatch: '*' }))
      },
    }
  }
  const bucket = new Storage({ projectId: scope.project ?? undefined }).bucket(await home.stateBucket())
  return {
    async read(key) {
      const [data] = await bucket.file(key).download()
      return data.toString()
    },
    async create(key, data) {
      await bucket.file(key).save(data, { resumable: false, preconditionOpts: { ifGenerationMatch: 0 } })
    },
  }
}
