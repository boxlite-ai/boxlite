/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { join } from 'node:path'

const apiRoot = join(__dirname, '..')
const filename = join(apiRoot, 'src/sample.ts')

// Every decorated position whose type TypeScript records, around one authored condition.
const source = `
import { Inject, Injectable } from '@nestjs/common'
import { DataSource } from 'typeorm'

@Injectable()
export class Sample {
  @Inject() source: DataSource
  constructor(private readonly db: DataSource, @Inject() private readonly at: Date) {}
  @Inject() pick(source: DataSource): DataSource {
    return source ? source : this.db
  }
}
`

type Method = 'process' | 'processAsync'

async function branches(transformer: { createTransformer: (options: object) => any }, method: Method) {
  const { code } = await transformer
    .createTransformer({ tsconfig: join(apiRoot, 'tsconfig.spec.json') })
    [method](source, filename, {
      config: { rootDir: apiRoot, cwd: apiRoot, testMatch: ['**/*.spec.ts'], testRegex: [], globals: {} },
      transformerConfig: {},
      supportsStaticESM: false,
      cacheFS: new Map(),
    })
  const instrumenter = require('istanbul-lib-instrument').createInstrumenter()
  instrumenter.instrumentSync(code, filename)
  return Object.values<{ type: string }>(instrumenter.lastFileCoverage().branchMap).map(({ type }) => type)
}

// Jest compiles loaded files with process, and files no test loads with processAsync.
describe.each<Method>(['process', 'processAsync'])('API Jest transformer %s', (method) => {
  it('reports only authored branches for a decorated class', async () => {
    expect(await branches(require('../test/jest-transformer.cjs'), method)).toEqual(['cond-expr'])
  })

  // Shows the fixture still produces guards, so the test above cannot pass for lack of them.
  it('starts from ts-jest output that contains generated type guards', async () => {
    expect((await branches(require('ts-jest').default, method)).length).toBeGreaterThan(1)
  })
})
