/** Error with the contracts §1 body shape: {"error": {code, message, next, ...details}}. */
export class HttpError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    readonly next?: string,
    readonly details: Record<string, unknown> = {},
  ) {
    super(message)
    this.name = 'HttpError'
  }

  /** Every body carries a `next`: the one given at the throw, else the code's default. */
  toBody(): { error: Record<string, unknown> } {
    return {
      error: { code: this.code, message: this.message, ...this.details, next: this.next || defaultNext(this.code) },
    }
  }
}

/**
 * What to do about an error of this code when the throw site gave nothing more specific. The
 * console and raw API callers read these as they are; the CLI may replace a missing or generic
 * one with a hint that names the exact command line.
 */
const NEXT_BY_CODE: Record<string, string> = {
  unauthenticated: 'check the active platform credential with `boxlite auth whoami`',
  not_found_app: 'check the App name and organization; `boxlite app init --app <name>` links the project',
  not_found_env: '`boxlite app status` lists the environments',
  not_found: '`boxlite app status` shows what this App has',
  insufficient_balance: 'Top up the organization, wait for the balance to sync, then retry.',
  forbidden: 'check the required App permissions on the organization API key',
  write_requires_flag: 'rerun with --write once you have checked the statement',
  unavailable: 'wait 30 s and rerun (at most 3 times); `boxlite app status` checks the connection',
  invalid_manifest: '`boxlite app deploy --check` lists every problem in boxlite.toml with its line',
  deploy_failed:
    '`boxlite app status --deployments` lists the deployments; `boxlite app logs --deployment N` shows why one failed',
  stale_base: '`boxlite app init --pull` brings boxlite.toml up to date; review the diff, then rerun',
  not_supported_yet: 'remove the unsupported setting and run `boxlite app deploy --check`',
  conflict:
    '`boxlite app status --deployments` shows what is running; check its progress with `boxlite app logs --deployment N --follow`',
  rate_limited: 'wait the Retry-After seconds, then rerun',
  sql_error: 'fix the SQL and rerun; `boxlite api GET /apps/APP/envs/ENV/db/schema` lists tables and columns',
  invalid_request: '`boxlite app --help` lists the App commands',
}

export function defaultNext(code: string): string {
  return NEXT_BY_CODE[code] ?? '`boxlite app status --details` shows the environment and recent errors'
}

const STATUS_BY_CODE: Record<string, number> = {
  unauthenticated: 401,
  not_found_app: 404,
  not_found_env: 404,
  not_found: 404,
  insufficient_balance: 403,
  forbidden: 403,
  write_requires_flag: 403,
  unavailable: 503,
  invalid_manifest: 422,
  deploy_failed: 409,
  stale_base: 409,
  not_supported_yet: 422,
  conflict: 409,
  rate_limited: 429,
  /** The App's SMTP server refused or did not answer (enduser/email-sender.ts). */
  smtp_error: 502,
}

/** Build an HttpError whose HTTP status follows from the code. */
export function fail(code: string, message: string, next?: string, details?: Record<string, unknown>): HttpError {
  return new HttpError(STATUS_BY_CODE[code] ?? 400, code, message, next, details)
}

/** Upstream (BoxLite/Neon/supervisor) failure; keeps the upstream status for diagnosis, never the request. */
export class UpstreamError extends Error {
  constructor(
    readonly service: string,
    readonly status: number,
    message: string,
    readonly body?: string,
  ) {
    super(`${service}: ${message}`)
    this.name = 'UpstreamError'
  }
}
