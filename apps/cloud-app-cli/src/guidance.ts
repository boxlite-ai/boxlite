import { MicrocloudError } from '@boxlite-ai/cloud-app-shared'
import { commandExamples, commandName, commandText, type CliMode } from './invocation.js'

/**
 * Makes every error actionable: a `next` that is a runnable command or a file edit (never "try
 * again"), and a `docs` pointer to the offline guide. Control-plane messages and their `next` are
 * kept when actionable. Local guidance uses the command syntax selected at the entry point.
 */

export interface ErrorContext {
  mode?: CliMode
  /** Command path, e.g. `app deployment`. */
  command: string
  /** The exact command line, for "rerun" hints. */
  commandLine: string
  env: string
  /** The error was raised in this process (a CLI bug), not answered by the control plane. */
  clientSide?: boolean
}

const GENERIC_NEXT = /^(retry|try again)( in a (moment|minute))?\.?$/i

const DOCS: Record<string, string> = {
  unauthenticated: 'boxlite-app docs setup',
  not_linked: 'boxlite-app docs setup',
  missing_api_url: 'boxlite-app docs setup',
  invalid_manifest: 'boxlite-app docs manifest',
  deploy_failed: 'boxlite-app docs deploy',
  stale_base: 'boxlite-app docs loop',
  sql_error: 'boxlite-app docs runtime',
  confirmation_required: 'boxlite-app docs rules',
}

function defaultNext(err: MicrocloudError, c: ErrorContext): string {
  const hint = commandExamples(c.mode)
  const help = `\`${commandName(c.mode)} ${c.command} --help\``
  switch (err.code) {
    case 'unauthenticated':
      if (c.mode === 'unified') return 'sign in with `boxlite auth login`, then run `boxlite app whoami`'
      return hint(
        'save your organization API key with `BOXLITE_API_URL=<url> BOXLITE_API_KEY=<key> boxlite-app login`, then `boxlite-app whoami`',
      )
    case 'not_found_app':
      return hint('check the App name and organization in the App prompt, then run `boxlite-app init --app <name>`')
    case 'not_found_env':
      return hint`\`boxlite-app app status\` lists the environments; pass --env <name>, or create it with \`boxlite-app app env create ${c.env}\``
    case 'not_found':
      return notFoundNext(err, c)
    case 'forbidden':
      return /main/.test(err.message)
        ? hint('put DDL in a new migration with `boxlite-app app db migration new <name>`')
        : 'check that the organization API key has permission for this operation'
    case 'unavailable':
      return hint`wait 30 s and rerun \`${c.commandLine}\` (at most 3 times); \`boxlite-app doctor\` checks the connection`
    case 'conflict':
      return hint(
        '`boxlite-app app deployments` shows what is running; wait for it with `boxlite-app app deployment <N> --follow`',
      )
    case 'sql_error':
      return hint('fix the SQL and rerun; `boxlite-app app db schema` lists tables and columns')
    case 'invalid_request':
    case 'usage':
      return `see ${help}`
    case 'invalid_link':
      return hint('delete .boxlite/link.json and run `boxlite-app init --app <name>`')
    case 'internal':
      // BOXLITE_DEBUG prints the stack of a CLI error; a control-plane 500 has none to print.
      return c.clientSide
        ? `rerun with BOXLITE_DEBUG=1 to get the stack trace: \`BOXLITE_DEBUG=1 ${c.commandLine}\``
        : hint`the platform failed internally; wait 30 s and rerun \`${c.commandLine}\` (at most 3 times), then \`boxlite-app doctor\` and report the message to the user`
    default:
      return hint`see ${help}, or \`boxlite-app doctor\``
  }
}

function notFoundNext(err: MicrocloudError, c: ErrorContext): string {
  const hint = commandExamples(c.mode)
  const m = err.message
  if (/deployment/.test(m) || /^(?:app )?(?:deployment|rollback)/.test(c.command))
    return hint('`boxlite-app app deployments` lists the deployment numbers')
  if (/schedule/.test(m)) return hint('`boxlite-app app schedule list` lists the schedules of the live spec')
  if (/no database/.test(m)) return hint('add [database] to boxlite.toml, then `boxlite-app apply --yes`')
  if (/table/.test(m)) return hint('`boxlite-app app db schema` lists the tables')
  if (/volume/.test(m) || /^(?:app )?volume/.test(c.command))
    return hint('`boxlite-app app volume ls` lists volumes and files')
  if (/spec/.test(m)) return hint('nothing is deployed yet: `boxlite-app deploy`')
  if (/service/.test(m)) return hint('`boxlite-app app services` lists the services')
  if (/snapshot/.test(m)) return hint('`boxlite-app app db snapshots` lists the snapshots')
  return `see \`${commandName(c.mode)} ${c.command} --help\``
}

export function refineError(err: MicrocloudError, c: ErrorContext): MicrocloudError {
  const next = err.next && !GENERIC_NEXT.test(err.next.trim()) ? err.next : defaultNext(err, c)
  const details = { ...err.details }
  if (!('docs' in details) && DOCS[err.code]) details.docs = commandText(DOCS[err.code]!, c.mode)
  return new MicrocloudError(err.code, err.message, next, details)
}

/** Commander's own errors (unknown command/option, missing argument) as `usage` errors with a concrete next. */
export function usageError(
  message: string,
  command: string,
  appSubcommands: readonly string[],
  name = 'boxlite-app',
): MicrocloudError {
  const clean = message
    .replace(/^error:\s*/i, '')
    .replace(/\s*\(Did you mean .*\)\s*$/s, '')
    .trim()
  const suggestion = /\(Did you mean (.+?)\?\)/.exec(message)?.[1]
  const unknown = /unknown command '([^']+)'/.exec(clean)?.[1]
  let next = `see \`${name} ${command ? `${command} ` : ''}--help\``
  if (unknown && command === '' && appSubcommands.includes(unknown))
    next = `\`${unknown}\` lives under app: \`boxlite-app app ${unknown}\``
  else if (suggestion) next = `did you mean \`${name} ${command ? `${command} ` : ''}${suggestion}\`?`
  return new MicrocloudError('usage', clean, next)
}
