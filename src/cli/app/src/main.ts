import { takePlatformConnection } from './context.js'
import { run } from './cli.js'

const prefix = JSON.parse(process.env.BOXLITE_APP_CLI_PREFIX ?? '[]') as string[]
delete process.env.BOXLITE_APP_CLI_PREFIX
run(process.argv.slice(2), {
  prefix,
  platform: takePlatformConnection(process.env),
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
