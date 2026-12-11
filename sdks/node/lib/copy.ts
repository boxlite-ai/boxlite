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

/** Stream raw tar bytes into `dest`; aborts automatically on stream or write errors. */
export async function copyInStream(
  box: Pick<JsBox, "openCopyIn">,
  stream: CopyStreamInput,
  dest: string,
  options?: CopyOptions,
): Promise<void> {
  const chunks = normalizeCopyStreamInput(stream);
  const writer = await box.openCopyIn(dest, options);
  let closed = false;
  try {
    for await (const chunk of chunks) {
      const buf = toBuffer(chunk);
      if (buf.length > 0) await writer.write(buf);
    }
    closed = true;
    await writer.close();
  } catch (err) {
    if (!closed) await writer.abort().catch(() => {});
    throw err;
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
