import { once } from "node:events";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { text } from "node:stream/consumers";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import {
  BoxliteRestOptions,
  JsBoxlite,
  SimpleBox,
  errorCode,
  type Boxlite,
  type MountOptions,
} from "../lib/index.js";

const boxId = "runtime-mounts-box";
const target = "/workspace/a & b";
const collection = `/v1/boxes/${boxId}/mounts`;
const detail = `${collection}/by-target?target=%2Fworkspace%2Fa+%26+b`;
const start = `/v1/boxes/${boxId}/start`;
const boxInfo = {
  box_id: boxId,
  status: "running",
  image: "alpine:latest",
  cpus: 1,
  memory_mib: 256,
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
  privileged: false, // read back before a SimpleBox may reuse the box
};

type Reply = { status: number; body?: unknown };

// A loopback server answers the box API's mount routes, so what the test
// reads back, and what the server saw, crossed the REST client and the binding.
describe("runtime mounts on a REST runtime", () => {
  let server: Server;
  let replies: Map<string, Reply>;
  let requests: Array<{ route: string; body: string }>;
  let runtime: Boxlite;

  beforeEach(async () => {
    replies = new Map();
    requests = [];
    server = createServer(async (req, res) => {
      const route = `${req.method} ${req.url}`;
      requests.push({ route, body: await text(req) });
      const { status, body } = replies.get(route) ?? { status: 404, body: {} };
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(body));
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const { port } = server.address() as AddressInfo;
    runtime = JsBoxlite.rest(
      new BoxliteRestOptions({ url: `http://127.0.0.1:${port}` }),
    );
  });

  afterEach(async () => {
    runtime.close();
    const closed = once(server, "close");
    server.close();
    server.closeAllConnections();
    await closed;
  });

  test("typed bind mounts share the Node and SimpleBox REST contract", async () => {
    const options = { source: "/host/project", target };
    const mount = { ...options, read_only: false, state: "mounted" };
    replies.set("GET /v1/config", {
      status: 200,
      body: { capabilities: { runtime_mounts_enabled: true } },
    });
    replies.set(`GET /v1/boxes/${boxId}`, { status: 200, body: boxInfo });
    replies.set(`POST ${collection}`, { status: 201, body: mount });
    replies.set(`GET ${collection}`, {
      status: 200,
      body: { mounts: [mount] },
    });
    replies.set(`GET ${detail}`, { status: 200, body: mount });
    replies.set(`DELETE ${detail}`, { status: 204 });

    const simple = new SimpleBox({
      image: "alpine:latest",
      runtime,
      name: boxId,
      reuseExisting: true,
    });
    expect(() => simple.mount).toThrow("Box has not been created");
    expect(await simple.getId()).toBe(boxId);
    const box = (await runtime.get(boxId))!;
    expect(await simple.mount.add({ ...options, type: "bind" })).toEqual({
      ...options,
      readOnly: false,
      state: "mounted",
      managedVolume: null,
      subPath: null,
    });
    const posted = requests.filter(
      ({ route }) => route === `POST ${collection}`,
    );
    expect(posted.map(({ body }) => JSON.parse(body))).toEqual([
      { ...options, read_only: false },
    ]);
    mount.state = "detaching";
    expect((await box.mount.get(target))?.state).toBe("detaching");
    expect(await simple.mount.list()).toEqual([
      {
        ...options,
        readOnly: false,
        state: "detaching",
        managedVolume: null,
        subPath: null,
      },
    ]);
    await simple.mount.remove(target);
    replies.set(`GET ${detail}`, { status: 200, body: null });
    replies.set(`GET ${collection}`, { status: 200, body: { mounts: [] } });
    replies.set(`DELETE ${detail}`, {
      status: 404,
      body: { error: { code: "not_found", message: "no mount" } },
    });
    expect(await box.mount.get(target)).toBeNull();
    expect(await box.mount.list()).toEqual([]);
    await expect(box.mount.remove(target).catch(errorCode)).resolves.toBe(
      "not_found",
    );
    const routes = requests.map(({ route }) => route);
    expect(routes).toContain(`GET ${detail}`);
    expect(routes).toContain(`DELETE ${detail}`);
  });

  test("a server without the capability answers unsupported", async () => {
    replies.set("GET /v1/config", {
      status: 200,
      body: { capabilities: { runtime_mounts_enabled: false } },
    });
    replies.set(`GET /v1/boxes/${boxId}`, { status: 200, body: boxInfo });
    const box = (await runtime.get(boxId))!;
    await expect(box.mount.list().catch(errorCode)).resolves.toBe(
      "unsupported",
    );
  });

  test("a stopped box saves a configured mount without starting", async () => {
    const options = { source: "/host/project", target };
    const saved = { ...options, read_only: false, state: "configured" };
    replies.set("GET /v1/config", {
      status: 200,
      body: { capabilities: { runtime_mounts_enabled: true } },
    });
    replies.set(`GET /v1/boxes/${boxId}`, {
      status: 200,
      body: { ...boxInfo, status: "stopped" },
    });
    replies.set(`POST ${collection}`, { status: 201, body: saved });
    replies.set(`GET ${collection}`, {
      status: 200,
      body: { mounts: [saved] },
    });
    replies.set(`GET ${detail}`, { status: 200, body: saved });
    replies.set(`DELETE ${detail}`, { status: 204 });

    const simple = new SimpleBox({
      image: "alpine:latest",
      runtime,
      name: boxId,
      reuseExisting: true,
    });
    expect(await simple.getId()).toBe(boxId);
    const box = (await runtime.get(boxId))!;
    const expected = {
      ...options,
      readOnly: false,
      state: "configured",
      managedVolume: null,
      subPath: null,
    };
    expect(await simple.mount.add(options)).toEqual(expected);
    expect(await box.mount.get(target)).toEqual(expected);
    expect(await simple.mount.list()).toEqual([expected]);
    await box.mount.remove(target);
    replies.set(`GET ${detail}`, { status: 200, body: null });
    replies.set(`GET ${collection}`, { status: 200, body: { mounts: [] } });
    expect(await box.mount.get(target)).toBeNull();
    expect(await simple.mount.list()).toEqual([]);
    expect(requests.map(({ route }) => route)).not.toContain(`POST ${start}`);
  });

  test.each([
    { selector: "my-data", source: undefined, type: undefined },
    {
      selector: "7adf5f5d-9830-4424-894e-58b36e97cc87",
      source: undefined,
      type: undefined,
    },
    { selector: "my-data", source: "", type: undefined },
    { selector: "my-data", source: "my-data", type: "volume" as const },
    {
      selector: "7adf5f5d-9830-4424-894e-58b36e97cc87",
      source: "7adf5f5d-9830-4424-894e-58b36e97cc87",
      type: "volume" as const,
    },
  ])(
    "runtime mounts accept a managed volume $selector with type $type and source $source",
    async ({ selector, source, type }) => {
      const volumeId = "7adf5f5d-9830-4424-894e-58b36e97cc87";
      const mount = {
        source: "",
        target,
        read_only: true,
        state: "mounted",
        managed_volume: volumeId,
        sub_path: undefined as string | undefined,
      };
      replies.set("GET /v1/config", {
        status: 200,
        body: { capabilities: { runtime_mounts_enabled: true } },
      });
      replies.set(`GET /v1/boxes/${boxId}`, { status: 200, body: boxInfo });
      replies.set(`POST ${collection}`, { status: 201, body: mount });
      replies.set(`GET ${collection}`, {
        status: 200,
        body: { mounts: [mount] },
      });
      replies.set(`GET ${detail}`, { status: 200, body: mount });
      replies.set(`DELETE ${detail}`, { status: 204 });
      const box = (await runtime.get(boxId))!;

      const added = await box.mount.add({
        managedVolume: type === undefined ? selector : undefined,
        type,
        source,
        target,
        readOnly: true,
      });

      const posted = requests.filter(
        ({ route }) => route === `POST ${collection}`,
      );
      expect(posted.map(({ body }) => JSON.parse(body))).toEqual([
        { source: "", managed_volume: selector, target, read_only: true },
      ]);
      const expected = {
        source: "",
        target,
        readOnly: true,
        state: "mounted",
        managedVolume: volumeId,
        subPath: null,
      };
      expect(added).toEqual(expected);
      mount.sub_path = "team/backend";
      expect(await box.mount.list()).toEqual([
        { ...expected, subPath: "team/backend" },
      ]);
      expect(await box.mount.get(target)).toEqual({
        ...expected,
        subPath: "team/backend",
      });
      await box.mount.remove(target);
      expect(requests.map(({ route }) => route)).toContain(`DELETE ${detail}`);
      replies.set(`GET ${detail}`, { status: 200, body: null });
      expect(await box.mount.get(target)).toBeNull();
    },
  );

  test.each([
    { type: "unknown", source: "/host/project" },
    { type: "", source: "/host/project" },
    { type: "Bind", source: "/host/project" },
    { type: "volume ", source: "my-data" },
    { type: "bind", source: "/host/project", managedVolume: "my-data" },
    { type: "volume", source: "my-data", managedVolume: "my-data" },
    { type: "volume", managedVolume: "my-data" },
    { type: "bind" },
    { type: "bind", source: "" },
    { type: "bind", source: " \t" },
    { type: "volume" },
    { type: "volume", source: "" },
    { type: "volume", source: " \t" },
  ])(
    "typed runtime mounts reject invalid input before POST: %j",
    async (input) => {
      replies.set("GET /v1/config", {
        status: 200,
        body: { capabilities: { runtime_mounts_enabled: true } },
      });
      replies.set(`GET /v1/boxes/${boxId}`, { status: 200, body: boxInfo });
      const box = (await runtime.get(boxId))!;

      await expect(
        box.mount.add({ ...input, target } as MountOptions).catch(errorCode),
      ).resolves.toBe("invalid_argument");

      expect(requests.map(({ route }) => route)).not.toContain(
        `POST ${collection}`,
      );
    },
  );

  test.each([
    {
      source: "/host/project",
      managedVolume: "my-data",
      status: 400,
      code: "invalid_argument",
    },
    {
      source: undefined,
      managedVolume: undefined,
      status: 400,
      code: "invalid_argument",
    },
    {
      source: undefined,
      managedVolume: "../bad",
      status: 400,
      code: "invalid_argument",
    },
    {
      source: undefined,
      managedVolume: "missing",
      status: 404,
      code: "not_found",
    },
  ])(
    "runtime mounts preserve source error $code for $managedVolume and $source",
    async ({ source, managedVolume, status, code }) => {
      replies.set("GET /v1/config", {
        status: 200,
        body: { capabilities: { runtime_mounts_enabled: true } },
      });
      replies.set(`GET /v1/boxes/${boxId}`, { status: 200, body: boxInfo });
      replies.set(`POST ${collection}`, {
        status,
        body: { error: { code, message: "mount source rejected" } },
      });
      const box = (await runtime.get(boxId))!;

      await expect(
        box.mount.add({ source, managedVolume, target }).catch(errorCode),
      ).resolves.toBe(code);

      const posted = requests.filter(
        ({ route }) => route === `POST ${collection}`,
      );
      expect(posted.map(({ body }) => JSON.parse(body))).toEqual([
        {
          source: source ?? "",
          ...(managedVolume === undefined
            ? {}
            : { managed_volume: managedVolume }),
          target,
          read_only: false,
        },
      ]);
    },
  );
});
