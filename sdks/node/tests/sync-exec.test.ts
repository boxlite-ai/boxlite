/**
 * Unit tests for SimpleBox.execSync, SyncExecResult, and SyncExecOptions (no VM required).
 */

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { SyncExecOptions, SyncExecResult } from "../lib/exec.js";

const mocks = vi.hoisted(() => ({
  create: vi.fn<() => Promise<unknown>>(),
  execSync: vi.fn<(...args: unknown[]) => Promise<SyncExecResult>>(),
}));

vi.mock("../lib/native.js", () => ({
  getJsBoxlite: () => ({
    withDefaultConfig: () => ({ create: mocks.create }),
  }),
  getNativeModule: () => ({}),
  getNativeBoxliteRestOptions: () => class {},
}));

import { SimpleBox } from "../lib/simplebox.js";

function sampleResult(overrides: Partial<SyncExecResult> = {}): SyncExecResult {
  return {
    exitCode: 0,
    stdout: "ok\n",
    stderr: "",
    stdoutTruncated: false,
    stderrTruncated: false,
    ...overrides,
  };
}

describe("SyncExecResult contract", () => {
  test("preserves truncation flags and optional errorMessage", () => {
    const result: SyncExecResult = {
      exitCode: 137,
      stdout: "partial out",
      stderr: "partial err",
      stdoutTruncated: true,
      stderrTruncated: true,
      errorMessage: "killed by signal 9",
    };

    expect(result.exitCode).toBe(137);
    expect(result.stdoutTruncated).toBe(true);
    expect(result.stderrTruncated).toBe(true);
    expect(result.errorMessage).toBe("killed by signal 9");
  });

  test("allows undefined errorMessage on normal exit", () => {
    const result = sampleResult({ exitCode: 0 });
    expect(result.errorMessage).toBeUndefined();
    expect(result.stdoutTruncated).toBe(false);
    expect(result.stderrTruncated).toBe(false);
  });
});

describe("SimpleBox.execSync", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.create.mockResolvedValue({ execSync: mocks.execSync });
    mocks.execSync.mockResolvedValue(sampleResult());
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  test("forwards variadic args form", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    const res = await box.execSync("echo", "hello", "world");

    expect(res).toEqual(sampleResult());
    expect(mocks.create).toHaveBeenCalledTimes(1);
    expect(mocks.execSync).toHaveBeenCalledWith(
      "echo",
      ["hello", "world"],
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
    );
  });

  test("forwards single command without args", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.execSync("true");

    expect(mocks.execSync).toHaveBeenCalledWith(
      "true",
      [],
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
    );
  });

  test("forwards args array without env", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.execSync("echo", ["hello"]);

    expect(mocks.execSync).toHaveBeenCalledWith(
      "echo",
      ["hello"],
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
    );
  });

  test("forwards args array + env form", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.execSync("env", ["-0"], { FOO: "bar", BAZ: "qux" });

    expect(mocks.execSync).toHaveBeenCalledWith(
      "env",
      ["-0"],
      [
        ["FOO", "bar"],
        ["BAZ", "qux"],
      ],
      undefined,
      undefined,
      undefined,
      undefined,
    );
  });

  test("forwards args array + env + SyncExecOptions form", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    const opts: SyncExecOptions = {
      cwd: "/workspace",
      user: "1000:1000",
      timeoutSecs: 12.5,
      maxOutputBytes: 4096,
    };
    const expected = sampleResult({
      exitCode: 7,
      stdoutTruncated: true,
      errorMessage: "truncated",
    });
    mocks.execSync.mockResolvedValueOnce(expected);

    const res = await box.execSync("sh", ["-c", "pwd"], { KEY: "VAL" }, opts);

    expect(res).toEqual(expected);
    expect(mocks.execSync).toHaveBeenCalledWith(
      "sh",
      ["-c", "pwd"],
      [["KEY", "VAL"]],
      "1000:1000",
      12.5,
      "/workspace",
      4096,
    );
  });

  test("forwards undefined env with SyncExecOptions", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.execSync("pwd", [], undefined, {
      cwd: "/tmp",
      maxOutputBytes: 2048,
    });

    expect(mocks.execSync).toHaveBeenCalledWith(
      "pwd",
      [],
      undefined,
      undefined,
      undefined,
      "/tmp",
      2048,
    );
  });
});
