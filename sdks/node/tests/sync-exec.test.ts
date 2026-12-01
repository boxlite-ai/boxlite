/**
 * Unit tests for SimpleBox.exec (sync: true / false), ExecResult, and ExecOptions (no VM required).
 */

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { ExecOptions, ExecResult, SyncExecResult } from "../lib/exec.js";

const mocks = vi.hoisted(() => ({
  create: vi.fn<() => Promise<unknown>>(),
  exec: vi.fn<(...args: unknown[]) => Promise<unknown>>(),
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

function sampleSyncResult(
  overrides: Partial<SyncExecResult> = {},
): SyncExecResult {
  return {
    exitCode: 0,
    stdout: "ok\n",
    stderr: "",
    stdoutTruncated: false,
    stderrTruncated: false,
    ...overrides,
  };
}

describe("ExecResult contract", () => {
  test("preserves truncation flags and optional errorMessage", () => {
    const result: ExecResult = {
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
    const result: ExecResult = sampleSyncResult({ exitCode: 0 });
    expect(result.errorMessage).toBeUndefined();
    expect(result.stdoutTruncated).toBe(false);
    expect(result.stderrTruncated).toBe(false);
  });
});

describe("SimpleBox.exec with sync option", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.exec.mockResolvedValue({
      stdout: async () => null,
      stderr: async () => null,
      wait: async () => ({ exitCode: 0 }),
    });
    mocks.create.mockResolvedValue({
      exec: mocks.exec,
      execSync: mocks.execSync,
    });
    mocks.execSync.mockResolvedValue(sampleSyncResult());
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  test("default exec uses streaming and does not call execSync", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    const res = await box.exec("echo", "hello", "world");

    expect(res).toEqual({
      exitCode: 0,
      stdout: "",
      stderr: "",
    });
    expect(mocks.exec).toHaveBeenCalledTimes(1);
    expect(mocks.execSync).not.toHaveBeenCalled();
  });

  test("rejects maxOutputBytes without sync: true before creating box", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    await expect(
      box.exec("echo", ["hello"], undefined, { maxOutputBytes: 4096 }),
    ).rejects.toThrow("maxOutputBytes requires sync: true");
    await expect(
      box.exec("echo", ["hello"], undefined, {
        sync: false,
        maxOutputBytes: 4096,
      }),
    ).rejects.toThrow("maxOutputBytes requires sync: true");
    expect(mocks.create).not.toHaveBeenCalled();
    expect(mocks.exec).not.toHaveBeenCalled();
    expect(mocks.execSync).not.toHaveBeenCalled();
  });

  test("array form with omitted env or sync: false uses streaming and snapshots args", async () => {
    let resolveCreate!: (box: unknown) => void;
    mocks.create.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveCreate = resolve;
        }),
    );

    const box = new SimpleBox({ image: "alpine:latest" });
    const args = ["original"];
    const promise = box.exec("echo", args, undefined, {
      cwd: "/tmp",
      user: "nobody",
      timeoutSecs: 5,
      sync: false,
    });
    args.push("mutated");
    args[0] = "changed";

    resolveCreate({ exec: mocks.exec, execSync: mocks.execSync });
    await promise;

    expect(mocks.exec).toHaveBeenCalledWith(
      "echo",
      ["original"],
      undefined,
      false,
      "nobody",
      5,
      "/tmp",
    );
    expect(mocks.execSync).not.toHaveBeenCalled();

    // Array overload with omitted env & options also compiles and uses streaming.
    await box.exec("echo", ["two-arg"]);
    expect(mocks.exec).toHaveBeenLastCalledWith(
      "echo",
      ["two-arg"],
      undefined,
      false,
      undefined,
      undefined,
      undefined,
    );
  });

  test("snapshots args array before _ensureBox resolves when sync: true", async () => {
    let resolveCreate!: (box: unknown) => void;
    mocks.create.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveCreate = resolve;
        }),
    );

    const box = new SimpleBox({ image: "alpine:latest" });
    const args = ["snap"];
    const promise = box.exec("echo", args, undefined, { sync: true });
    args[0] = "mutated";

    resolveCreate({ exec: mocks.exec, execSync: mocks.execSync });
    await promise;

    expect(mocks.execSync).toHaveBeenCalledWith(
      "echo",
      ["snap"],
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
    );
  });

  test("forwards args array + env + ExecOptions with sync: true", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    const opts: ExecOptions = {
      cwd: "/workspace",
      user: "1000:1000",
      timeoutSecs: 12.5,
      sync: true,
      maxOutputBytes: 4096,
    };
    const expected = sampleSyncResult({
      exitCode: 7,
      stdoutTruncated: true,
      errorMessage: "truncated",
    });
    mocks.execSync.mockResolvedValueOnce(expected);

    const res = await box.exec("sh", ["-c", "pwd"], { KEY: "VAL" }, opts);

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
    expect(mocks.exec).not.toHaveBeenCalled();
  });

  test("forwards undefined env with ExecOptions and sync: true", async () => {
    const box = new SimpleBox({ image: "alpine:latest" });
    await box.exec("pwd", [], undefined, {
      cwd: "/tmp",
      sync: true,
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
