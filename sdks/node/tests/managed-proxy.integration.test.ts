import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test, vi } from "vitest";
import { BoxliteRestOptions, JsBoxlite } from "../lib/index.js";

test.each([undefined, 0])(
  "rejects a native addon with proxy contract %s before dispatch",
  async (marker) => {
    vi.resetModules();
    vi.doMock("../native/boxlite.js", () => ({
      OUTBOUND_PROXY_CONTRACT: marker,
    }));
    try {
      await expect(import("../lib/index.js")).rejects.toThrow(
        "native module does not match this Node SDK",
      );
    } finally {
      vi.doUnmock("../native/boxlite.js");
      vi.resetModules();
    }
  },
);

test("managed_proxy requires explicit null to unbind", async () => {
  const writes: unknown[] = [];
  const path = "/v1/boxes/managed-box";
  const server = createServer(async (req, res) => {
    res.setHeader("Content-Type", "application/json");
    if (req.method === "GET" && req.url === path) {
      res.end(
        JSON.stringify({
          box_id: "managed-box",
          image: "alpine",
          cpus: 1,
          memory_mib: 512,
          status: "running",
          created_at: "2026-07-14T00:00:00Z",
          updated_at: "2026-07-14T00:00:00Z",
        }),
      );
    } else if (req.method === "GET" && req.url === "/v1/config") {
      res.end(
        JSON.stringify({
          capabilities: { outbound_proxy_registry_enabled: true },
        }),
      );
    } else if (req.method === "PUT" && req.url === path + "/network/outbound") {
      const chunks: Buffer[] = [];
      for await (const chunk of req) chunks.push(chunk);
      const body = JSON.parse(Buffer.concat(chunks).toString());
      writes.push(body);
      res.end(JSON.stringify({ mode: "enabled", allow_net: [], ...body }));
    } else {
      res.writeHead(404).end();
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const runtime = JsBoxlite.rest(
    new BoxliteRestOptions({
      url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    }),
  );
  try {
    const box = await runtime.get("managed-box");
    if (!box) throw new Error("Missing test Box");
    const network = box.network;
    for (const args of [
      [],
      [undefined],
      [{ proxy: undefined }],
      [{ proxy: null, mode: "enabled" }],
      [{ proxy: "office" }, "blocked"],
    ]) {
      const call = async () =>
        Reflect.apply(network.updateOutbound, network, args);
      const result = await Promise.allSettled([call()]);
      expect(writes).toStrictEqual([]);
      expect(result[0].status).toBe("rejected");
    }
    expect(await network.updateOutbound({ proxy: "office" })).toMatchObject({
      state: "accepted",
    });
    await network.updateOutbound({ mode: "enabled" }, "proxy");
    expect(await network.updateOutbound({ proxy: null })).toMatchObject({
      state: "accepted",
    });
    expect(writes).toStrictEqual([
      { proxy: "office" },
      { mode: "enabled", allow_net: [], udp: "proxy" },
      { proxy: null },
    ]);
  } finally {
    runtime.close();
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});

test("managed_proxy checks replacement identity before opening the transport", async () => {
  const runtime = JsBoxlite.rest(
    new BoxliteRestOptions({ url: "http://127.0.0.1:1" }),
  );
  try {
    const pending = runtime.outboundProxies().list();
    globalThis.gc?.();
    await expect(pending).rejects.toThrow(/HTTPS/);
    const registry = runtime.outboundProxies();
    await expect(registry.get("office")).rejects.toThrow(/HTTPS/);
    await expect(
      registry.create("office", "https://proxy.example"),
    ).rejects.toThrow(/HTTPS/);
    const credential = { username: "example", password: "placeholder" };
    await expect(
      registry.create("office", "https://proxy.example", null),
    ).rejects.toThrow(/HTTPS/);
    const registrationId = "4071a5f8-fa8d-436e-a628-2f69c0ef491a";
    await expect(registry.remove("office", "invalid")).rejects.toThrow(
      /registration ID/,
    );
    await expect(registry.remove("office", registrationId)).rejects.toThrow(
      /HTTPS/,
    );
    await expect(
      registry.update("office", { registrationId, clearCredential: true }),
    ).rejects.toThrow(/HTTPS/);
    await expect(
      registry.update("office", { credential, registrationId }),
    ).rejects.toThrow(/registration ID and URL/);
    await expect(
      registry.update("office", {
        credential,
        registrationId: "invalid",
        url: "https://proxy.example",
      }),
    ).rejects.toThrow(/registration ID and URL/);
    await expect(
      registry.update("office", {
        credential,
        registrationId,
        url: "https://proxy.example",
      }),
    ).rejects.toThrow(/HTTPS/);
  } finally {
    runtime.close();
  }
});

test("managed_proxy native create preserves admission and omits an unset proxy", async () => {
  const writes: unknown[] = [];
  const server = createServer(async (req, res) => {
    res.setHeader("Content-Type", "application/json");
    if (req.method === "GET" && req.url === "/v1/config") {
      res.end(
        JSON.stringify({
          capabilities: { outbound_proxy_registry_enabled: true },
        }),
      );
    } else if (req.method === "POST" && req.url === "/v1/boxes") {
      const chunks: Buffer[] = [];
      for await (const chunk of req) chunks.push(chunk);
      const body = JSON.parse(Buffer.concat(chunks).toString());
      writes.push(body.network?.outbound);
      if (writes.length === 2) {
        res.writeHead(201).end(
          JSON.stringify({
            box_id: "created-box",
            status: "running",
            created_at: "2026-07-14T00:00:00Z",
            updated_at: "2026-07-14T00:00:00Z",
            image: "alpine",
            cpus: 1,
            memory_mib: 512,
            network: {
              outbound: { mode: "enabled", proxy: "office", udp: "proxy" },
              inbound: { mode: "disabled" },
            },
          }),
        );
        return;
      }
      res.writeHead(writes.length === 1 ? 408 : 502).end(
        JSON.stringify({
          boxId: "existing-box",
        }),
      );
    } else {
      res.writeHead(404).end();
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const runtime = JsBoxlite.rest(
    new BoxliteRestOptions({
      url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    }),
  );
  try {
    const failure = await runtime
      .create({ image: "alpine", proxy: null })
      .catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(Error);
    expect(writes).toHaveLength(1);
    expect(writes[0] ?? {}).not.toHaveProperty("proxy");
    expect(writes[0] ?? {}).not.toHaveProperty("udp");
    const box = await runtime.create({
      image: "alpine",
      proxy: "office",
      udp: "proxy",
    });
    expect(writes[1]).toMatchObject({ proxy: "office", udp: "proxy" });
    const uncertain = await runtime
      .create({ image: "alpine", proxy: "office", udp: "blocked" })
      .catch((e: unknown) => e);
    expect(writes[2]).toMatchObject({ proxy: "office", udp: "blocked" });
    for (let i = 0; i < 3; i++) globalThis.gc?.();
    expect(uncertain).toBeInstanceOf(Error);
    expect(uncertain).toMatchObject({
      admission: "unknown",
      boxId: "existing-box",
      httpStatus: 502,
    });
    expect(box.id).toBe("created-box");
    expect(failure).toMatchObject({
      admission: "admitted",
      boxId: "existing-box",
      httpStatus: 408,
    });
  } finally {
    runtime.close();
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});
