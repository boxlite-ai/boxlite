/**
 * Integration tests for sync commands through JsBox.exec and SimpleBox.exec over a REST transport.
 *
 * No VM is needed: a local loopback HTTP server answers box, config, and exec
 * routes so the native napi-rs binding, Rust REST client, and TypeScript wrapper
 * all run for real.
 */

import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { afterAll, beforeAll, describe, expect, test } from "vitest";
import {
  BoxliteRestOptions,
  JsBoxlite,
  SimpleBox,
  errorCode,
  type Boxlite,
} from "../lib/index.js";
import type { SyncExecResult } from "../lib/exec.js";
import type { JsBox } from "../lib/native-contracts.js";

const BOX = "sync-exec-box";

const BOX_JSON = {
  box_id: BOX,
  name: null,
  status: "running",
  created_at: "2026-07-14T00:00:00Z",
  updated_at: "2026-07-14T00:00:00Z",
  pid: 42,
  image: "alpine:latest",
  cpus: 1,
  memory_mib: 512,
  privileged: false,
  auto_resume: true,
};

async function rejectionOf(call: () => Promise<unknown>): Promise<Error> {
  try {
    await call();
  } catch (err) {
    return err as Error;
  }
  throw new Error("expected the call to reject");
}

let server: Server;
let port = 0;
let requests: Array<{ method: string; url: string; body: string }> = [];
let configReplies: Array<{ status: number; body: string }> = [];
let execReplies: Array<{ status: number; body: string }> = [];
let runtime: Boxlite;

beforeAll(async () => {
  server = createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => {
      const body = Buffer.concat(chunks).toString("utf8");
      const url = req.url ?? "";
      const method = req.method ?? "";
      requests.push({ method, url, body });

      if (url === "/v1/config" && method === "GET") {
        const reply = configReplies.shift() ?? {
          status: 200,
          body: JSON.stringify({
            capabilities: {
              sync_exec_enabled: true,
              exec_user_enabled: true,
            },
          }),
        };
        res.writeHead(reply.status, { "Content-Type": "application/json" });
        res.end(reply.body);
        return;
      }

      if (url === "/v1/boxes" && method === "POST") {
        res.writeHead(201, { "Content-Type": "application/json" });
        res.end(JSON.stringify(BOX_JSON));
        return;
      }

      if (url === `/v1/boxes/${BOX}` && method === "GET") {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify(BOX_JSON));
        return;
      }

      if (url === `/v1/boxes/${BOX}/exec` && method === "POST") {
        const reply = execReplies.shift();
        if (!reply) {
          res.writeHead(500).end("no scripted exec reply left");
          return;
        }
        res.writeHead(reply.status, { "Content-Type": "application/json" });
        res.end(reply.body);
        return;
      }

      res.writeHead(404).end();
    });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  port = (server.address() as AddressInfo).port;
  runtime = JsBoxlite.rest(
    new BoxliteRestOptions({ url: `http://127.0.0.1:${port}` }),
  );
});

afterAll(async () => {
  runtime.close();
  server.closeAllConnections();
  await new Promise<void>((resolve) => server.close(() => resolve()));
});

async function nativeBox(): Promise<JsBox> {
  const box = await runtime.get(BOX);
  expect(box).not.toBeNull();
  return box!;
}

function runSync(box: JsBox, command: string): Promise<SyncExecResult> {
  return box.exec(
    command,
    [],
    undefined,
    false,
    undefined,
    undefined,
    undefined,
    true,
  );
}

describe("sync exec over REST transport", () => {
  test("JsBox.exec with sync sends one request and decodes truncation and errorMessage", async () => {
    const box = await nativeBox();
    requests = [];
    configReplies = [
      {
        status: 200,
        body: JSON.stringify({
          capabilities: { sync_exec_enabled: true, exec_user_enabled: true },
        }),
      },
    ];
    execReplies = [
      {
        status: 200,
        body: JSON.stringify({
          exit_code: 7,
          stdout: "out",
          stderr: "err",
          stdout_truncated: true,
          stderr_truncated: false,
          error_message: "diagnostic",
        }),
      },
    ];

    const result: SyncExecResult = await box.exec(
      "echo",
      ["hi"],
      [["K", "V"]],
      false,
      "1000:1000",
      1.5,
      "/tmp",
      true,
      2048,
    );

    expect(result).toEqual({
      exitCode: 7,
      stdout: "out",
      stderr: "err",
      stdoutTruncated: true,
      stderrTruncated: false,
      errorMessage: "diagnostic",
    });

    const execReq = requests.find(
      (r) => r.method === "POST" && r.url === `/v1/boxes/${BOX}/exec`,
    );
    expect(execReq).toBeDefined();
    expect(JSON.parse(execReq!.body)).toEqual({
      command: "echo",
      args: ["hi"],
      env: { K: "V" },
      user: "1000:1000",
      working_dir: "/tmp",
      timeout_seconds: 1.5,
      tty: false,
      sync: true,
      max_output_bytes: 2048,
    });
  });

  test("SimpleBox.exec(..., { sync: true }) works end-to-end against REST loopback", async () => {
    const rt = JsBoxlite.rest(
      new BoxliteRestOptions({ url: `http://127.0.0.1:${port}` }),
    );
    const simple = new SimpleBox({
      image: "alpine:latest",
      runtime: rt,
      autoRemove: false,
    });

    requests = [];
    configReplies = [
      {
        status: 200,
        body: JSON.stringify({
          capabilities: { sync_exec_enabled: true, exec_user_enabled: true },
        }),
      },
    ];
    execReplies = [
      {
        status: 200,
        body: JSON.stringify({
          exit_code: 0,
          stdout: "hello\n",
          stderr: "",
          stdout_truncated: false,
          stderr_truncated: false,
          error_message: null,
        }),
      },
    ];

    const result = await simple.exec(
      "echo",
      ["hello"],
      { GREETING: "hi" },
      { cwd: "/workspace", timeoutSecs: 10, sync: true, maxOutputBytes: 4096 },
    );

    expect(result).toEqual({
      exitCode: 0,
      stdout: "hello\n",
      stderr: "",
      stdoutTruncated: false,
      stderrTruncated: false,
    });

    const execReq = requests.find(
      (r) => r.method === "POST" && r.url === `/v1/boxes/${BOX}/exec`,
    );
    expect(execReq).toBeDefined();
    expect(JSON.parse(execReq!.body)).toMatchObject({
      command: "echo",
      args: ["hello"],
      env: { GREETING: "hi" },
      working_dir: "/workspace",
      timeout_seconds: 10,
      tty: false,
      sync: true,
      max_output_bytes: 4096,
    });

    rt.close();
  });

  test("rejects invalid maxOutputBytes and empty command before sending exec POST", async () => {
    const box = await nativeBox();
    requests = [];
    execReplies = [];

    for (const badLimit of [
      -1,
      1.5,
      Number.NaN,
      Number.POSITIVE_INFINITY,
      0,
      1023,
      10_485_761,
    ]) {
      const err = await rejectionOf(() =>
        box.exec(
          "true",
          [],
          undefined,
          false,
          undefined,
          undefined,
          undefined,
          true,
          badLimit,
        ),
      );
      expect(errorCode(err)).toBe("invalid_argument");
    }

    const emptyCmdErr = await rejectionOf(() => runSync(box, ""));
    expect(errorCode(emptyCmdErr)).toBe("invalid_argument");

    const badTimeoutErr = await rejectionOf(() =>
      box.exec("true", [], undefined, false, undefined, 0.05, undefined, true),
    );
    expect(errorCode(badTimeoutErr)).toBe("invalid_argument");

    // Untyped callers can still send combinations that the overloads reject.
    const untyped = box.exec.bind(box) as (
      ...args: unknown[]
    ) => Promise<unknown>;
    const rest = [undefined, undefined, undefined];
    const limitWithoutSync = await rejectionOf(() =>
      untyped("true", [], undefined, false, ...rest, false, 4096),
    );
    expect(errorCode(limitWithoutSync)).toBe("invalid_argument");
    expect(limitWithoutSync.message).toContain("requires sync: true");
    const ttyWithSync = await rejectionOf(() =>
      untyped("true", [], undefined, true, ...rest, true),
    );
    expect(errorCode(ttyWithSync)).toBe("invalid_argument");

    expect(requests.filter((r) => r.url.endsWith("/exec"))).toHaveLength(0);
  });

  test("rejects with unsupported when sync_exec_enabled capability is disabled", async () => {
    const rt = JsBoxlite.rest(
      new BoxliteRestOptions({ url: `http://127.0.0.1:${port}` }),
    );
    const box = await rt.get(BOX);
    expect(box).not.toBeNull();

    requests = [];
    configReplies = [
      {
        status: 200,
        body: JSON.stringify({ capabilities: { sync_exec_enabled: false } }),
      },
    ];

    const err = await rejectionOf(() => runSync(box!, "true"));
    expect(errorCode(err)).toBe("unsupported");
    expect(requests.filter((r) => r.url.endsWith("/exec"))).toHaveLength(0);
    rt.close();
  });

  test("maps HTTP 408 timeout error", async () => {
    const rt = JsBoxlite.rest(
      new BoxliteRestOptions({ url: `http://127.0.0.1:${port}` }),
    );
    const box = await rt.get(BOX);
    expect(box).not.toBeNull();

    requests = [];
    configReplies = [
      {
        status: 200,
        body: JSON.stringify({ capabilities: { sync_exec_enabled: true } }),
      },
    ];
    execReplies = [
      {
        status: 408,
        body: JSON.stringify({
          error: {
            message: "execution timed out",
            type: "TimeoutError",
            code: "timeout",
          },
        }),
      },
    ];

    const err = await rejectionOf(() => runSync(box!, "true"));
    expect(errorCode(err)).toBe("internal");
    expect(err.message).toContain("server timed out: execution timed out");
    rt.close();
  });

  test("reports unexpected HTTP 201 Created response", async () => {
    const rt = JsBoxlite.rest(
      new BoxliteRestOptions({ url: `http://127.0.0.1:${port}` }),
    );
    const box = await rt.get(BOX);
    expect(box).not.toBeNull();

    requests = [];
    configReplies = [
      {
        status: 200,
        body: JSON.stringify({ capabilities: { sync_exec_enabled: true } }),
      },
    ];
    execReplies = [
      {
        status: 201,
        body: JSON.stringify({ execution_id: "exec-123" }),
      },
    ];

    const err = await rejectionOf(() => runSync(box!, "true"));
    expect(err.message).toContain("201 Created");
    expect(err.message).toContain("started an asynchronous execution");
    expect(err.message).toContain("exec-123");
    rt.close();
  });
});
