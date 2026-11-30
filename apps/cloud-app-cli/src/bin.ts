import { takePlatformConnection } from './context.js'
import { run } from './cli.js'

const mode = process.env.BOXLITE_APP_CLI_MODE === 'unified' ? 'unified' : 'standalone'
const prefix = mode === 'unified' ? (JSON.parse(process.env.BOXLITE_APP_CLI_PREFIX ?? '[]') as string[]) : []
delete process.env.BOXLITE_APP_CLI_MODE
delete process.env.BOXLITE_APP_CLI_PREFIX
run(process.argv.slice(2), {
  prefix,
  mode,
  platform: mode === 'unified' ? takePlatformConnection(process.env) : undefined,
  cwd: process.cwd(),
  env: process.env,
  io: {
    stdout: process.stdout,
    stderr: process.stderr,
    stdin: process.stdin,
    isTTY: Boolean(process.stdout.isTTY && process.stdin.isTTY),
  },
}).then(
  (code) => {
    process.exitCode = code
  },
  (e) => {
    process.stderr.write(`error: ${(e as Error).stack ?? e}\n`)
    process.exitCode = 1
  },
)
