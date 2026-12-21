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
} from "../lib/index.js";

const boxId = "runtime-mounts-box";
const target = "/workspace/a & b";
const volumeId = "7adf5f5d-9830-4424-894e-58b36e97cc87";
const mountSources = [undefined, "my-data", volumeId];
const collection = `/v1/boxes/${boxId}/mounts`;
const detail = `${collection}/by-target?target=%2Fworkspace%2Fa+%26+b`;
const start = `/v1/boxes/${boxId}/start`;
const boxInfo = {
  box_id: boxId,
  name: boxId,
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

  test.each(mountSources)("mounts via REST: %s", async (volume) => {
    const source = volume ? "" : "/host/project";
    const options = { source, managedVolume: volume, target };
    const mount = {
      ...options,
      read_only: false,
      state: "mounted",
      managed_volume: volume ? volumeId : null,
      sub_path: null as string | null,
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

    const simple = new SimpleBox({
      image: "alpine:latest",
      runtime,
      name: boxId,
      reuseExisting: true,
    });
    expect(() => simple.mount).toThrow("Box has not been created");
    expect(await simple.getId()).toBe(boxId);
    const box = (await runtime.get(boxId))!;
    const expected = {
      ...options,
      readOnly: false,
      state: "mounted",
      managedVolume: volume ? volumeId : null,
      subPath: null as string | null,
    };
    expect(await simple.mount.add(options)).toEqual(expected);
    const posted = requests.filter(
      ({ route }) => route === `POST ${collection}`,
    );
    expect(posted.map(({ body }) => JSON.parse(body))).toEqual([
      {
        source: options.source,
        target,
        read_only: false,
        ...(volume ? { managed_volume: volume } : {}),
      },
    ]);
    mount.state = expected.state = "detaching";
    if (volume) {
      mount.sub_path = expected.subPath = "team/backend";
    }
    expect(await box.mount.get(target)).toEqual(expected);
    expect(await simple.mount.list()).toEqual([expected]);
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
    if (volume) {
      replies.set(`POST ${collection}`, {
        status: 400,
        body: { error: { code: "invalid_argument", message: "mixed" } },
      });
      const mixed = { ...options, source: "/host/project" };
      await expect(box.mount.add(mixed).catch(errorCode)).resolves.toBe(
        "invalid_argument",
      );
    }
    const routes = requests.map(({ route }) => route);
    expect(routes).toContain(`GET ${detail}`);
    expect(routes).toContain(`DELETE ${detail}`);
  });

  test("a volume subPath crosses the REST boundary", async () => {
    const options = {
      source: "",
      managedVolume: "my-data",
      subPath: "team/backend",
      target,
    };
    // The server answers in the REST wire shape, not in the binding's camel case.
    const wire = {
      source: "",
      target,
      read_only: false,
      state: "mounted",
      managed_volume: volumeId,
      sub_path: "team/backend",
    };
    replies.set("GET /v1/config", {
      status: 200,
      body: { capabilities: { runtime_mounts_enabled: true } },
    });
    replies.set(`GET /v1/boxes/${boxId}`, { status: 200, body: boxInfo });
    replies.set(`POST ${collection}`, { status: 201, body: wire });
    replies.set(`GET ${detail}`, { status: 200, body: wire });

    const box = (await runtime.get(boxId))!;
    const expected = {
      ...options,
      readOnly: false,
      state: "mounted",
      managedVolume: volumeId,
      subPath: "team/backend",
    };
    expect(await box.mount.add(options)).toEqual(expected);
    const posted = requests.filter(
      ({ route }) => `POST ${collection}` === route,
    );
    expect(posted.map(({ body }) => JSON.parse(body))).toEqual([
      {
        source: "",
        target,
        read_only: false,
        managed_volume: "my-data",
        sub_path: "team/backend",
      },
    ]);
    expect(await box.mount.get(target)).toEqual(expected);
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
    const expected = { ...options, readOnly: false, state: "configured" };
    expect(await simple.mount.add(options)).toMatchObject(expected);
    expect(await box.mount.get(target)).toMatchObject(expected);
    expect(await simple.mount.list()).toMatchObject([expected]);
    await box.mount.remove(target);
    replies.set(`GET ${detail}`, { status: 200, body: null });
    replies.set(`GET ${collection}`, { status: 200, body: { mounts: [] } });
    expect(await box.mount.get(target)).toBeNull();
    expect(await simple.mount.list()).toEqual([]);
    expect(requests.map(({ route }) => route)).not.toContain(`POST ${start}`);
  });
});
