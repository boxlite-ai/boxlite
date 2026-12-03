/**
 * Result of a completed command execution.
 *
 * Contains the exit code and collected stdout/stderr output.
 * Used by SimpleBox and specialized box classes that collect
 * output into strings rather than streaming.
 *
 * @example
 * ```typescript
 * const result = await simpleBox.exec('ls', '-la');
 * console.log(`Exit code: ${result.exitCode}`);
 * console.log(`Output:\n${result.stdout}`);
 * if (result.stderr) {
 *   console.error(`Errors:\n${result.stderr}`);
 * }
 * ```
 */
export interface ExecResult {
  /**
   * Process exit code (0 = success, non-zero = error)
   */
  exitCode: number;

  /**
   * Standard output (stdout) as a string
   */
  stdout: string;

  /**
   * Standard error (stderr) as a string
   */
  stderr: string;

  /**
   * True if stdout exceeded maxOutputBytes or guest output buffering dropped data (sync mode)
   */
  stdoutTruncated?: boolean;

  /**
   * True if stderr exceeded maxOutputBytes or guest output buffering dropped data (sync mode)
   */
  stderrTruncated?: boolean;

  /**
   * Diagnostic error message when process died unexpectedly (sync mode)
   */
  errorMessage?: string;
}

/**
 * Result of a low-level synchronous command execution (`JsBox.execSync`).
 */
export interface SyncExecResult {
  /** Process exit code (0 = success, non-zero = error) */
  exitCode: number;

  /** Standard output (stdout) as a string (may be truncated if maxOutputBytes exceeded or guest output buffering dropped data) */
  stdout: string;

  /** Standard error (stderr) as a string (may be truncated if maxOutputBytes exceeded or guest output buffering dropped data) */
  stderr: string;

  /**
   * True if stdout exceeded maxOutputBytes or guest output buffering dropped data.
   * Returned UTF-8 text may be slightly longer in bytes than maxOutputBytes when
   * invalid UTF-8 sequences are replaced or a truncation boundary splits a multi-byte character.
   */
  stdoutTruncated: boolean;

  /**
   * True if stderr exceeded maxOutputBytes or guest output buffering dropped data.
   * Returned UTF-8 text may be slightly longer in bytes than maxOutputBytes when
   * invalid UTF-8 sequences are replaced or a truncation boundary splits a multi-byte character.
   */
  stderrTruncated: boolean;

  /** Diagnostic error message when process died unexpectedly */
  errorMessage?: string;
}

/**
 * Options for command execution (`SimpleBox.exec`).
 */
export interface ExecOptions {
  /** Working directory inside the container */
  cwd?: string;

  /** Run as specified user */
  user?: string;

  /** Execution timeout in seconds (0.1..=300.0, default 30.0 when sync is true) */
  timeoutSecs?: number;

  /** Use synchronous non-interactive fast path instead of streaming (default: false) */
  sync?: boolean;

  /** Maximum bytes to capture for stdout/stderr when sync is true (1024..=10485760, default 1048576) */
  maxOutputBytes?: number;
}

/**
 * Result of a low-level synchronous command execution (`JsBox.execSync`).
 */
export interface SyncExecResult {
  /** Process exit code (0 = success, non-zero = error) */
  exitCode: number;

  /** Standard output (stdout) as a string (may be truncated if maxOutputBytes exceeded) */
  stdout: string;

  /** Standard error (stderr) as a string (may be truncated if maxOutputBytes exceeded or guest output buffering dropped data) */
  stderr: string;

  /**
   * True if stdout exceeded maxOutputBytes or guest output buffering dropped data.
   * Returned UTF-8 text may be slightly longer in bytes than maxOutputBytes when
   * invalid UTF-8 sequences are replaced or a truncation boundary splits a multi-byte character.
   */
  stdoutTruncated: boolean;

  /**
   * True if stderr exceeded maxOutputBytes or guest output buffering dropped data.
   * Returned UTF-8 text may be slightly longer in bytes than maxOutputBytes when
   * invalid UTF-8 sequences are replaced or a truncation boundary splits a multi-byte character.
   */
  stderrTruncated: boolean;

  /** Diagnostic error message when process died unexpectedly */
  errorMessage?: string;
}

/**
 * Options for command execution (`SimpleBox.exec`).
 */
export interface ExecOptions {
  /** Working directory inside the container */
  cwd?: string;

  /** Run as specified user */
  user?: string;

  /** Execution timeout in seconds (0.1..=300.0, default 30.0 when sync is true) */
  timeoutSecs?: number;

  /** Use synchronous non-interactive fast path instead of streaming (default: false) */
  sync?: boolean;

  /** Maximum bytes to capture for stdout/stderr when sync is true (1024..=10485760, default 1048576) */
  maxOutputBytes?: number;
}
