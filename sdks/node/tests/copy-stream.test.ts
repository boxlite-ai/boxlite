/**
 * Unit tests for streaming copy APIs: copyInStream / copyOutStream (no VM required).
 */

import { Readable } from "node:stream";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  copyInStream,
  copyOutStream,
  type ByteReadableStream,
  type CopyOptions,
} from "../lib/copy.js";
import type {
  JsCopyInWriter,
  JsCopyOutStream,
} from "../lib/native-contracts.js";

const mocks = vi.hoisted(() => ({
  create: vi.fn<() => Promise<unknown>>(),
  openCopyIn: vi.fn<(...args: unknown[]) => Promise<JsCopyInWriter>>(),
  copyOutStream: vi.fn<(...args: unknown[]) => Promise<JsCopyOutStream>>(),
}));

vi.mock("../lib/native.js", () => ({
  getJsBoxlite: () => ({
    withDefaultConfig: () => ({ create: mocks.create }),
  }),
  getNativeModule: () => ({}),
  getNativeBoxliteRestOptions: () => class {},
}));

import { SimpleBox } from "../lib/simplebox.js";

function makeWriter(overrides: Partial<JsCopyInWriter> = {}) {
  const chunks: Buffer[] = [];
  const writer = {
    write: vi.fn(async (chunk: Buffer) => {
      chunks.push(Buffer.from(chunk));
    }),
    close: vi.fn(async () => {}),
    abort: vi.fn(async () => {}),
    ...overrides,
  };
  return { writer, chunks };
}

function makeOutStream(
  items: Array<Buffer | Error>,
  overrides: Partial<JsCopyOutStream> = {},
) {
  let index = 0;
  const stream = {
    next: vi.fn(async () => {
      if (index >= items.length) return null;
      const item = items[index++];
      if (item instanceof Error) throw item;
      return item;
    }),
    close: vi.fn(async () => {}),
    ...overrides,
  };
  return stream;
}

describe("copyInStream", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.create.mockResolvedValue({
      openCopyIn: mocks.openCopyIn,
      copyOutStream: mocks.copyOutStream,
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  test("streams an AsyncIterable of Buffer and Uint8Array subarrays and closes writer", async () => {
    const { writer, chunks } = makeWriter();
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const backing = new Uint8Array([0, 65, 66, 67, 0]);
    async function* source() {
      yield Buffer.from("hdr:");
      yield new Uint8Array(0); // empty chunk skipped
      yield backing.subarray(1, 4); // "ABC" with non-zero byteOffset
    }

    const opts: CopyOptions = { overwrite: false };
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.copyInStream(source(), "/root/data", opts);

    expect(mocks.openCopyIn).toHaveBeenCalledWith("/root/data", opts);
    expect(writer.write).toHaveBeenCalledTimes(2);
    expect(Buffer.concat(chunks).toString("utf-8")).toBe("hdr:ABC");
    expect(writer.close).toHaveBeenCalledTimes(1);
    expect(writer.abort).not.toHaveBeenCalled();
  });

  test("streams a synchronous Iterable of Uint8Array chunks", async () => {
    const { writer, chunks } = makeWriter();
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const box = new SimpleBox({ image: "alpine:latest" });
    await box.copyInStream(
      [new Uint8Array([104, 105]), Buffer.from("!")],
      "/root/sync",
    );

    expect(Buffer.concat(chunks).toString("utf-8")).toBe("hi!");
    expect(writer.close).toHaveBeenCalledTimes(1);
    expect(writer.abort).not.toHaveBeenCalled();
  });

  test("streams a Node.js Readable stream", async () => {
    const { writer, chunks } = makeWriter();
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const readable = Readable.from([
      Buffer.from("node-"),
      Buffer.from("stream"),
    ]);
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.copyInStream(readable, "/root/node");

    expect(Buffer.concat(chunks).toString("utf-8")).toBe("node-stream");
    expect(writer.close).toHaveBeenCalledTimes(1);
    expect(writer.abort).not.toHaveBeenCalled();
  });

  test("streams a native Web ReadableStream", async () => {
    const { writer, chunks } = makeWriter();
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const webStream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode("web-"));
        controller.enqueue(new TextEncoder().encode("stream"));
        controller.close();
      },
    });
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.copyInStream(webStream, "/root/web");

    expect(Buffer.concat(chunks).toString("utf-8")).toBe("web-stream");
    expect(writer.close).toHaveBeenCalledTimes(1);
    expect(writer.abort).not.toHaveBeenCalled();
  });

  test("streams a getReader()-only Web ReadableStream to EOF without cancelling", async () => {
    const { writer, chunks } = makeWriter();
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const cancel = vi.fn(async () => {});
    const releaseLock = vi.fn();
    const parts = [new Uint8Array([111, 107]), new Uint8Array([33])];
    let index = 0;
    const readerOnlyStream: ByteReadableStream = {
      getReader: () => ({
        read: async () =>
          index < parts.length
            ? { done: false, value: parts[index++] }
            : { done: true, value: undefined },
        cancel,
        releaseLock,
      }),
    };

    const box = new SimpleBox({ image: "alpine:latest" });
    await box.copyInStream(readerOnlyStream, "/root/polyfill-ok");

    expect(Buffer.concat(chunks).toString("utf-8")).toBe("ok!");
    expect(cancel).not.toHaveBeenCalled();
    expect(releaseLock).toHaveBeenCalledTimes(1);
    expect(writer.close).toHaveBeenCalledTimes(1);
    expect(writer.abort).not.toHaveBeenCalled();
  });

  test("streams a getReader()-only Web ReadableStream and cancels reader on write error", async () => {
    const { writer } = makeWriter({
      write: vi.fn().mockRejectedValueOnce(new Error("guest write failed")),
    });
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const cancel = vi.fn(async () => {});
    const releaseLock = vi.fn();
    let reads = 0;
    const readerOnlyStream: ByteReadableStream = {
      getReader: () => ({
        read: async () =>
          reads++ === 0
            ? { done: false, value: new Uint8Array([1, 2, 3]) }
            : { done: true, value: undefined },
        cancel,
        releaseLock,
      }),
    };

    await expect(
      copyInStream(
        { openCopyIn: mocks.openCopyIn },
        readerOnlyStream,
        "/root/polyfill",
      ),
    ).rejects.toThrow("guest write failed");

    expect(cancel).toHaveBeenCalledTimes(1);
    expect(releaseLock).toHaveBeenCalledTimes(1);
    expect(writer.abort).toHaveBeenCalledTimes(1);
    expect(writer.close).not.toHaveBeenCalled();
  });

  test("aborts writer and rethrows original error when source stream throws", async () => {
    const { writer, chunks } = makeWriter({
      abort: vi.fn().mockRejectedValueOnce(new Error("secondary abort error")),
    });
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    async function* failingSource() {
      yield Buffer.from("partial");
      throw new Error("disk read failed");
    }

    const box = new SimpleBox({ image: "alpine:latest" });
    await expect(
      box.copyInStream(failingSource(), "/root/broken"),
    ).rejects.toThrow("disk read failed");

    expect(Buffer.concat(chunks).toString("utf-8")).toBe("partial");
    expect(writer.abort).toHaveBeenCalledTimes(1);
    expect(writer.close).not.toHaveBeenCalled();
  });

  test("aborts writer when stream yields a non-Uint8Array chunk", async () => {
    const { writer } = makeWriter();
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    async function* badChunks() {
      yield "not-bytes" as unknown as Uint8Array;
    }

    const box = new SimpleBox({ image: "alpine:latest" });
    await expect(box.copyInStream(badChunks(), "/root/bad")).rejects.toThrow(
      TypeError,
    );

    expect(writer.abort).toHaveBeenCalledTimes(1);
    expect(writer.close).not.toHaveBeenCalled();
  });

  test("rejects invalid stream argument before creating box or opening writer", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    for (const invalid of [null, undefined, "string", Buffer.from("raw"), 42]) {
      await expect(
        box.copyInStream(invalid as never, "/root/nope"),
      ).rejects.toThrow(TypeError);
    }
    expect(mocks.create).not.toHaveBeenCalled();
    expect(mocks.openCopyIn).not.toHaveBeenCalled();
  });

  test("does not call abort when close() itself fails", async () => {
    const { writer } = makeWriter({
      close: vi.fn().mockRejectedValueOnce(new Error("corrupt tar")),
    });
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const box = new SimpleBox({ image: "alpine:latest" });
    await expect(
      box.copyInStream([Buffer.from("bad")], "/root/tar"),
    ).rejects.toThrow("corrupt tar");

    expect(writer.close).toHaveBeenCalledTimes(1);
    expect(writer.abort).not.toHaveBeenCalled();
  });

  test("captures Readable error emitted during _ensureBox without unhandled error", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    let resolveCreate!: (value: unknown) => void;
    mocks.create.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveCreate = resolve;
        }),
    );

    const readable = new Readable({ read() {} });
    const box = new SimpleBox({ image: "alpine:latest" });
    const promise = box.copyInStream(readable, "/root/missing");
    // Attach rejection handler immediately so assertion controls inspection.
    const outcome = promise.then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ ok: false as const, error }),
    );

    readable.emit("error", new Error("ENOENT: missing.tar"));
    resolveCreate({
      openCopyIn: mocks.openCopyIn,
      copyOutStream: mocks.copyOutStream,
    });

    try {
      const result = await outcome;
      expect(unhandled).toHaveLength(0);
      expect(result.ok).toBe(false);
      if (!result.ok) {
        expect((result.error as Error).message).toContain("ENOENT");
      }
      expect(mocks.openCopyIn).not.toHaveBeenCalled();
    } finally {
      process.off("uncaughtException", onUncaught);
    }
  });

  test("captures Readable error emitted during openCopyIn and aborts opened writer", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    const { writer } = makeWriter();
    let resolveOpen!: (value: JsCopyInWriter) => void;
    mocks.openCopyIn.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveOpen = resolve;
        }),
    );

    const readable = new Readable({ read() {} });
    const promise = copyInStream(
      { openCopyIn: mocks.openCopyIn },
      readable,
      "/root/missing",
    );
    const outcome = promise.then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ ok: false as const, error }),
    );

    readable.emit("error", new Error("ENOENT: during-open"));
    resolveOpen(writer);

    try {
      const result = await outcome;
      expect(unhandled).toHaveLength(0);
      expect(result.ok).toBe(false);
      if (!result.ok) {
        expect((result.error as Error).message).toContain(
          "ENOENT: during-open",
        );
      }
      expect(writer.abort).toHaveBeenCalledTimes(1);
      expect(writer.close).not.toHaveBeenCalled();
    } finally {
      process.off("uncaughtException", onUncaught);
    }
  });

  test("handles Readable.destroy(err) called before copyInStream without unhandled error or listener leak", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    const readable = new Readable({ read() {} });
    readable.destroy(new Error("boom-before"));

    const box = new SimpleBox({ image: "alpine:latest" });
    try {
      await expect(
        box.copyInStream(readable, "/root/destroyed"),
      ).rejects.toThrow("boom-before");
      await new Promise<void>((resolve) => setImmediate(resolve));
      expect(unhandled).toHaveLength(0);
      expect(readable.listenerCount("error")).toBe(0);
      expect(mocks.openCopyIn).not.toHaveBeenCalled();
    } finally {
      process.off("uncaughtException", onUncaught);
    }
  });

  test("handles Readable.destroy(err) called during pending _ensureBox without unhandled error or listener leak", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    let resolveCreate!: (value: unknown) => void;
    mocks.create.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveCreate = resolve;
        }),
    );

    const readable = new Readable({ read() {} });
    const box = new SimpleBox({ image: "alpine:latest" });
    const promise = box.copyInStream(readable, "/root/destroyed-mid");
    const outcome = promise.then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ ok: false as const, error }),
    );

    readable.destroy(new Error("boom-mid"));
    resolveCreate({
      openCopyIn: mocks.openCopyIn,
      copyOutStream: mocks.copyOutStream,
    });

    try {
      const result = await outcome;
      await new Promise<void>((resolve) => setImmediate(resolve));
      expect(unhandled).toHaveLength(0);
      expect(result.ok).toBe(false);
      if (!result.ok) {
        expect((result.error as Error).message).toContain("boom-mid");
      }
      expect(readable.listenerCount("error")).toBe(0);
      expect(mocks.openCopyIn).not.toHaveBeenCalled();
    } finally {
      process.off("uncaughtException", onUncaught);
    }
  });

  test("handles Readable with async _destroy(err) without unhandled error or listener leak", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    const readable = new Readable({
      read() {},
      destroy(err, callback) {
        setTimeout(() => callback(err), 30);
      },
    });
    const delayedErr = new Error("delayed-boom");
    readable.destroy(delayedErr);

    const box = new SimpleBox({ image: "alpine:latest" });
    try {
      let caught: unknown;
      try {
        await box.copyInStream(readable, "/root/delayed-destroy");
      } catch (err) {
        caught = err;
      }
      expect(caught).toBe(delayedErr);
      await new Promise<void>((resolve) => setTimeout(resolve, 80));
      expect(unhandled).toHaveLength(0);
      expect(readable.listenerCount("error")).toBe(0);
      expect(readable.listenerCount("close")).toBe(0);
      expect(mocks.openCopyIn).not.toHaveBeenCalled();
    } finally {
      process.off("uncaughtException", onUncaught);
    }
  });

  test("aborts writer and rejects with source error when Readable destroys during backpressured write", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    let rejectWrite!: (err: unknown) => void;
    let writeStarted!: () => void;
    const writeStartedPromise = new Promise<void>((resolve) => {
      writeStarted = resolve;
    });

    const writer: JsCopyInWriter = {
      write: vi.fn(
        () =>
          new Promise<void>((_resolve, reject) => {
            rejectWrite = reject;
            writeStarted();
          }),
      ),
      close: vi.fn(async () => {}),
      abort: vi.fn(async () => {
        rejectWrite?.(new Error("invalid state: copy-in writer is aborted"));
      }),
    };
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const readable = new Readable({ read() {} });
    readable.push(Buffer.from("chunk-1"));

    const promise = copyInStream(
      { openCopyIn: mocks.openCopyIn },
      readable,
      "/root/backpressure-err",
    );
    const outcome = promise.then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ ok: false as const, error }),
    );

    const sourceErr = new Error("mid-backpressure-boom");
    try {
      await writeStartedPromise;
      readable.destroy(sourceErr);

      const result = await Promise.race([
        outcome,
        new Promise<never>((_, reject) =>
          setTimeout(
            () => reject(new Error("copyInStream hung during backpressure")),
            500,
          ),
        ),
      ]);
      await new Promise<void>((resolve) => setImmediate(resolve));

      expect(unhandled).toHaveLength(0);
      expect(writer.abort).toHaveBeenCalledTimes(1);
      expect(writer.close).not.toHaveBeenCalled();
      expect(result.ok).toBe(false);
      if (!result.ok) {
        expect(result.error).toBe(sourceErr);
      }
      // Verify our early-error guard removed both listeners (Node's async
      // iterator may retain its own internal lowercase `onerror` listener
      // after `return()` on a destroyed stream).
      expect(
        readable.listeners("error").filter((fn) => fn.name === "onError"),
      ).toHaveLength(0);
      expect(
        readable.listeners("close").filter((fn) => fn.name === "onClose"),
      ).toHaveLength(0);
    } finally {
      process.off("uncaughtException", onUncaught);
      rejectWrite?.(new Error("cleanup"));
    }
  });

  test("does not leak listeners when called repeatedly on an already-closed errored Readable", async () => {
    const doneErr = new Error("already-destroyed");
    const readable = new Readable({ read() {} });
    const tempErrorHandler = () => {};
    readable.on("error", tempErrorHandler);
    await new Promise<void>((resolve) => {
      readable.once("close", resolve);
      readable.destroy(doneErr);
    });
    readable.off("error", tempErrorHandler);

    const box = new SimpleBox({ image: "alpine:latest" });
    for (let i = 0; i < 2; i++) {
      let caught: unknown;
      try {
        await box.copyInStream(readable, "/root/already-closed");
      } catch (err) {
        caught = err;
      }
      expect(caught).toBe(doneErr);
    }
    expect(readable.listenerCount("error")).toBe(0);
    expect(readable.listenerCount("close")).toBe(0);
    expect(mocks.openCopyIn).not.toHaveBeenCalled();
  });

  test("preserves original writer.write() error when for-await destroys unended Readable", async () => {
    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    const writeErr = new Error("guest write failed");
    const { writer } = makeWriter({
      write: vi.fn().mockRejectedValueOnce(writeErr),
    });
    mocks.openCopyIn.mockResolvedValueOnce(writer);

    const readable = new Readable({ read() {} });
    readable.push(Buffer.from("chunk-before-write-failure"));

    try {
      let caught: unknown;
      try {
        await copyInStream(
          { openCopyIn: mocks.openCopyIn },
          readable,
          "/root/write-fails-first",
        );
      } catch (err) {
        caught = err;
      }
      await new Promise<void>((resolve) => setImmediate(resolve));
      expect(caught).toBe(writeErr);
      expect(writer.abort).toHaveBeenCalledTimes(1);
      expect(writer.close).not.toHaveBeenCalled();
      expect(unhandled).toHaveLength(0);
    } finally {
      process.off("uncaughtException", onUncaught);
    }
  });
});

describe("copyOutStream", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.create.mockResolvedValue({
      openCopyIn: mocks.openCopyIn,
      copyOutStream: mocks.copyOutStream,
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  test("yields all chunks and closes native stream on EOF", async () => {
    const nativeStream = makeOutStream([
      Buffer.from("part-1-"),
      Buffer.from("part-2"),
    ]);
    mocks.copyOutStream.mockResolvedValueOnce(nativeStream);

    const opts: CopyOptions = { followSymlinks: true };
    const box = new SimpleBox({ image: "alpine:latest" });
    const received: Buffer[] = [];
    for await (const chunk of box.copyOutStream("/root/file", opts)) {
      received.push(chunk);
    }

    expect(mocks.copyOutStream).toHaveBeenCalledWith("/root/file", opts);
    expect(Buffer.concat(received).toString("utf-8")).toBe("part-1-part-2");
    expect(nativeStream.close).toHaveBeenCalledTimes(1);
  });

  test("closes native stream in finally on early break", async () => {
    const nativeStream = makeOutStream([
      Buffer.from("first"),
      Buffer.from("second"),
      Buffer.from("third"),
    ]);
    mocks.copyOutStream.mockResolvedValueOnce(nativeStream);

    const box = new SimpleBox({ image: "alpine:latest" });
    const received: Buffer[] = [];
    for await (const chunk of box.copyOutStream("/root/large")) {
      received.push(chunk);
      break;
    }

    expect(received.map((b) => b.toString("utf-8"))).toEqual(["first"]);
    expect(nativeStream.next).toHaveBeenCalledTimes(1);
    expect(nativeStream.close).toHaveBeenCalledTimes(1);
  });

  test("closes native stream when consumer throws inside loop", async () => {
    const nativeStream = makeOutStream([
      Buffer.from("first"),
      Buffer.from("second"),
    ]);
    mocks.copyOutStream.mockResolvedValueOnce(nativeStream);

    await expect(
      (async () => {
        for await (const _chunk of copyOutStream(
          { copyOutStream: mocks.copyOutStream },
          "/root/file",
        )) {
          throw new Error("consumer aborted");
        }
      })(),
    ).rejects.toThrow("consumer aborted");

    expect(nativeStream.close).toHaveBeenCalledTimes(1);
  });

  test("closes native stream and propagates error when stream.next() rejects", async () => {
    const nativeStream = makeOutStream([
      Buffer.from("head"),
      new Error("guest disconnected"),
    ]);
    mocks.copyOutStream.mockResolvedValueOnce(nativeStream);

    const box = new SimpleBox({ image: "alpine:latest" });
    const received: Buffer[] = [];
    await expect(
      (async () => {
        for await (const chunk of box.copyOutStream("/root/file")) {
          received.push(chunk);
        }
      })(),
    ).rejects.toThrow("guest disconnected");

    expect(received.map((b) => b.toString("utf-8"))).toEqual(["head"]);
    expect(nativeStream.close).toHaveBeenCalledTimes(1);
  });
});
