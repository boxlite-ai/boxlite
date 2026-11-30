import { MicrocloudError } from '@boxlite-ai/cloud-app-shared'
import type { Command } from 'commander'
import { open } from 'node:fs/promises'
import { resolve } from 'node:path'
import type { MakeCtx } from '../cli.js'
import { describe } from '../meta.js'
import { readJsonInput, requireCheck } from './common.js'

export function registerUploads(app: Command, make: MakeCtx): void {
  const upload = app.command('upload').description('prepare a source snapshot for this App')
  describe(
    upload
      .command('start')
      .description('create an upload session and return the missing file hashes')
      .option('--manifest <file>', 'JSON array of source files, or - for stdin (default: local project)')
      .action(async (opts, cmd: Command) => {
        const ctx = await make(cmd)
        const api = await ctx.appApi()
        const files = opts.manifest ? await readJsonInput(ctx, opts.manifest) : (await requireCheck(ctx)).upload.files
        if (!Array.isArray(files)) throw new MicrocloudError('usage', 'the upload manifest must be an array of files')
        ctx.out.document(await api.createUpload(files))
      }),
    { json: '{ upload_id, missing: string[] }', exits: [2, 3, 4, 7] },
  )
  describe(
    upload
      .command('put <id> <sha256> <file>')
      .description('upload one missing file from disk or stdin (-)')
      .action(async (id: string, sha: string, file: string, _opts, cmd: Command) => {
        if (!/^[a-f0-9]{64}$/.test(sha)) throw new MicrocloudError('usage', 'provide a SHA-256 from upload start')
        const ctx = await make(cmd)
        const api = await ctx.appApi()
        const handle =
          file === '-'
            ? undefined
            : await open(resolve(ctx.cwd, file)).catch((e: NodeJS.ErrnoException) => {
                if (e.code === 'ENOENT') throw new MicrocloudError('not_found', `no such file: ${file}`)
                throw e
              })
        const fileStream = handle?.createReadStream()
        try {
          ctx.out.document(await api.putFile(id, sha, fileStream ?? ctx.io.stdin))
        } finally {
          fileStream?.destroy()
          await handle?.close()
        }
      }),
    { json: '{ sha256, bytes, deduped }', exits: [2, 3, 4] },
  )
  describe(
    upload
      .command('complete <id>')
      .description('finish this App’s upload and return the reusable source snapshot')
      .action(async (id: string, _opts, cmd: Command) => {
        const ctx = await make(cmd)
        ctx.out.document(await (await ctx.appApi()).completeUpload(id))
      }),
    { json: '{ snapshot_id, files, bytes }', exits: [2, 3, 4] },
  )
}
