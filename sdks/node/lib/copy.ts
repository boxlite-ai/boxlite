import type { JsBox } from "./native-contracts.js";

/**
 * Options for copying files between host and container.
 *
 * To copy a directory's contents rather than the directory, end the source
 * path with `/.` as `docker cp` does (`"/app/."`). Build it as a string —
 * `path.join` drops the trailing `.`.
 */
export interface CopyOptions {
  /** Copy directories recursively (default: true). */
  recursive?: boolean;

  /** Overwrite existing files (default: true). */
  overwrite?: boolean;

  /** Follow symbolic links instead of copying the link itself. */
  followSymlinks?: boolean;
}

/** Structural contract for a Web `ReadableStream` of byte chunks. */
export interface ByteReadableStream {
  getReader(): {
    read(): Promise<{ done: boolean; value?: Uint8Array }>;
    cancel(reason?: unknown): Promise<void>;
    releaseLock(): void;
  };
}

/** Accepted inputs for streaming tar uploads (Node `Readable`, Web `ReadableStream`, iterables). */
export type CopyStreamInput =
  AsyncIterable<Uint8Array> | Iterable<Uint8Array> | ByteReadableStream;

const hasFn = (o: object, k: PropertyKey): boolean =>
  k in o && typeof (o as Record<PropertyKey, unknown>)[k] === "function";

async function* readWeb(s: ByteReadableStream): AsyncGenerator<Uint8Array> {
  const r = s.getReader();
  let done = false;
  try {
    for (let n = await r.read(); !n.done; n = await r.read()) {
      if (n.value !== undefined) yield n.value;
    }
    done = true;
  } finally {
    if (!done) await r.cancel().catch(() => {});
    r.releaseLock();
  }
}

/** @internal Validate and normalize supported stream inputs before opening native handles. */
export function normalizeCopyStreamInput(
  s: CopyStreamInput,
): AsyncIterable<Uint8Array> | Iterable<Uint8Array> {
  if (typeof s === "object" && s !== null && !(s instanceof Uint8Array)) {
    if (hasFn(s, Symbol.asyncIterator)) return s as AsyncIterable<Uint8Array>;
    if (hasFn(s, "getReader")) return readWeb(s as ByteReadableStream);
    if (hasFn(s, Symbol.iterator)) return s as Iterable<Uint8Array>;
  }
  throw new TypeError("copyInStream expects an iterable or ReadableStream");
}

function toBuffer(c: unknown): Buffer {
  if (Buffer.isBuffer(c)) return c;
  if (c instanceof Uint8Array)
    return Buffer.from(c.buffer, c.byteOffset, c.byteLength);
  throw new TypeError("copyInStream chunks must be Buffer or Uint8Array");
}

interface EarlyErrorGuard {
  hasError(): boolean;
  throwIfErrored(): void;
  setOnError(cb: ((err: unknown) => void) | null): void;
  dispose(): void;
}

const hasDestroyEventsFinished = (
  emitter: Record<PropertyKey, unknown>,
): boolean => {
  const rs = emitter._readableState;
  if (typeof rs === "object" && rs !== null) {
    const state = rs as Record<PropertyKey, unknown>;
    return state.errorEmitted === true || state.closeEmitted === true;
  }
  return false;
};

/** @internal Capture early `'error'` events on Node Readables before `for await` attaches. */
export function captureEarlyStreamError(stream: unknown): EarlyErrorGuard {
  if (typeof stream !== "object" || stream === null) {
    return {
      hasError: () => false,
      throwIfErrored() {},
      setOnError() {},
      dispose() {},
    };
  }
  const emitter = stream as Record<PropertyKey, unknown>;
  const hasOn = typeof emitter.on === "function";
  const remove =
    typeof emitter.off === "function"
      ? emitter.off.bind(emitter)
      : typeof emitter.removeListener === "function"
        ? emitter.removeListener.bind(emitter)
        : null;
  if (!hasOn || remove === null) {
    return {
      hasError: () => false,
      throwIfErrored() {},
      setOnError() {},
      dispose() {},
    };
  }
  // If a Node Readable has already finished emitting `'error'`/`'close'`,
  // no further events will arrive — record the error without attaching listeners.
  if (
    "errored" in emitter &&
    emitter.errored != null &&
    hasDestroyEventsFinished(emitter)
  ) {
    const err = emitter.errored;
    let notified = false;
    return {
      hasError: () => true,
      throwIfErrored() {
        throw err;
      },
      setOnError(cb) {
        if (cb !== null && !notified) {
          notified = true;
          cb(err);
        }
      },
      dispose() {},
    };
  }
  const on = (
    emitter.on as (
      event: string,
      listener: (...args: unknown[]) => void,
    ) => void
  ).bind(emitter);
  const off = (
    remove as (event: string, listener: (...args: unknown[]) => void) => void
  ).bind(emitter);
  let hasError = false;
  let firstError: unknown = undefined;
  let errorEventFired = false;
  let disposed = false;
  let cleaned = false;
  let onErrorCallback: ((err: unknown) => void) | null = null;
  let callbackFired = false;

  const syncErrored = () => {
    if (!hasError && "errored" in emitter && emitter.errored != null) {
      hasError = true;
      firstError = emitter.errored;
    }
  };
  const notifyCallback = () => {
    if (onErrorCallback !== null && !callbackFired) {
      callbackFired = true;
      onErrorCallback(firstError);
    }
  };
  const cleanup = () => {
    if (cleaned) return;
    cleaned = true;
    off("error", onError);
    off("close", onClose);
  };
  const onError = (err: unknown) => {
    errorEventFired = true;
    if (!hasError) {
      hasError = true;
      firstError = err;
    }
    notifyCallback();
    if (disposed) cleanup();
  };
  const onClose = () => {
    if (disposed) cleanup();
  };

  syncErrored();
  on("error", onError);
  on("close", onClose);

  return {
    hasError() {
      syncErrored();
      return hasError;
    },
    throwIfErrored() {
      syncErrored();
      if (hasError) throw firstError;
    },
    setOnError(cb) {
      onErrorCallback = cb;
      if (cb !== null) {
        syncErrored();
        if (hasError) notifyCallback();
      }
    },
    dispose() {
      disposed = true;
      onErrorCallback = null;
      syncErrored();
      // `Readable.destroy(err)` (including async `_destroy(err, cb)`) sets
      // `errored` synchronously while `errorEmitted`/`closeEmitted` remain
      // `false` until the real event fires. Keep the self-removing listeners
      // only while those events are still pending.
      if (hasError && !errorEventFired && !hasDestroyEventsFinished(emitter)) {
        return;
      }
      cleanup();
    },
  };
}

/** Stream raw tar bytes into `dest`; aborts automatically on stream or write errors. */
export async function copyInStream(
  box: Pick<JsBox, "openCopyIn">,
  stream: CopyStreamInput,
  dest: string,
  options?: CopyOptions,
): Promise<void> {
  const chunks = normalizeCopyStreamInput(stream);
  const earlyError = captureEarlyStreamError(chunks);
  try {
    earlyError.throwIfErrored();
    const writer = await box.openCopyIn(dest, options);
    let closed = false;
    let hasPrimaryError = false;
    let primaryError: unknown = undefined;
    let abortPromise: Promise<unknown> | null = null;
    const abortOnce = () => {
      if (abortPromise === null) {
        abortPromise = writer.abort().catch(() => {});
      }
      return abortPromise;
    };
    earlyError.setOnError(() => {
      if (!closed && !hasPrimaryError) void abortOnce();
    });
    try {
      earlyError.throwIfErrored();
      for await (const chunk of chunks) {
        try {
          const buf = toBuffer(chunk);
          if (buf.length > 0) await writer.write(buf);
        } catch (writeErr) {
          if (!earlyError.hasError()) {
            hasPrimaryError = true;
            primaryError = writeErr;
            earlyError.setOnError(null);
          }
          throw writeErr;
        }
        earlyError.throwIfErrored();
      }
      earlyError.throwIfErrored();
      closed = true;
      await writer.close();
    } catch (err) {
      if (!closed) await abortOnce();
      if (hasPrimaryError) throw primaryError;
      if (closed) throw err;
      earlyError.throwIfErrored();
      throw err;
    } finally {
      earlyError.setOnError(null);
    }
  } finally {
    earlyError.dispose();
  }
}

/** Stream raw tar bytes out of `src`; always closes the native handle in `finally`. */
export async function* copyOutStream(
  box: Pick<JsBox, "copyOutStream">,
  src: string,
  options?: CopyOptions,
): AsyncGenerator<Buffer> {
  const stream = await box.copyOutStream(src, options);
  try {
    let chunk: Buffer | null;
    while ((chunk = await stream.next()) !== null) yield chunk;
  } finally {
    await stream.close();
  }
}
