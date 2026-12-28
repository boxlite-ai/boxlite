import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test } from "vitest";
import {
  BoxliteRestOptions,
  JsBoxlite,
  getNativeModule,
} from "../lib/index.js";

let nativeAvailable = true;
try {
  getNativeModule();
} catch {
  nativeAvailable = false;
}

test.skipIf(!nativeAvailable)(
  "managed_proxy requires explicit null to unbind",
  async () => {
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
      } else if (
        req.method === "PUT" &&
        req.url === path + "/network/outbound"
      ) {
        const chunks: Buffer[] = [];
        for await (const chunk of req) chunks.push(chunk);
        const body = JSON.parse(Buffer.concat(chunks).toString());
        writes.push(body);
        res.end(JSON.stringify({ mode: "enabled", allow_net: [], ...body }));
      } else {
        res.writeHead(404).end();
      }
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const runtime = JsBoxlite.rest(
      new BoxliteRestOptions({
        url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
      }),
    );
    try {
      const box = await runtime.get("managed-box");
      if (!box) throw new Error("Missing test Box");
      const network = box.network;
      for (const args of [[], [undefined]]) {
        const call = async () =>
          Reflect.apply(network.setManagedProxy, network, args);
        const result = await Promise.allSettled([call()]);
        expect(writes).toStrictEqual([]);
        expect(result[0].status).toBe("rejected");
      }
      await network.setManagedProxy("office");
      await network.updateOutbound({ mode: "enabled" }, "proxy");
      await network.setManagedProxy(null);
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
  },
);

test.skipIf(!nativeAvailable)(
  "managed_proxy checks replacement identity before opening the transport",
  async () => {
    const runtime = JsBoxlite.rest(
      new BoxliteRestOptions({ url: "http://127.0.0.1:1" }),
    );
    try {
      const registry = runtime.outboundProxies();
      const credential = { username: "example", password: "placeholder" };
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
  },
);

test.skipIf(!nativeAvailable)(
  "managed_proxy native create preserves admission and omits an unset proxy",
  async () => {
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
        res.writeHead(408).end(
          JSON.stringify({
            boxId: "existing-box",
          }),
        );
      } else {
        res.writeHead(404).end();
      }
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const runtime = JsBoxlite.rest(
      new BoxliteRestOptions({
        url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
      }),
    );
    try {
      const result = await runtime.createWithOutboundProxy(
        { image: "alpine" },
        null,
      );
      expect(result.box == null).toBe(true);
      expect(result.error).toMatchObject({
        admission: "admitted",
        boxId: "existing-box",
        httpStatus: 408,
      });
      expect(writes).toHaveLength(1);
      expect(writes[0] ?? {}).not.toHaveProperty("proxy");
      expect(writes[0] ?? {}).not.toHaveProperty("udp");
      await runtime.createWithOutboundProxy(
        { image: "alpine" },
        "office",
        null,
        "proxy",
      );
      expect(writes[1]).toMatchObject({ proxy: "office", udp: "proxy" });
    } finally {
      runtime.close();
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  },
);
