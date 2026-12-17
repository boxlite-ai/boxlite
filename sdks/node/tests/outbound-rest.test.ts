import { existsSync, readdirSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test } from "vitest";

const native = new URL("../native/", import.meta.url);
const built =
  existsSync(native) && readdirSync(native).some((f) => f.endsWith(".node"));

test.skipIf(!built)("outbound REST requests", async () => {
  const { JsBoxlite, BoxliteRestOptions, SimpleBox } =
    await import("../lib/index.js");
  const writes: unknown[] = [];
  const boxes = new Map<string, object>();
  const server = createServer(async (req, res) => {
    const path = req.url!;
    res.setHeader("Content-Type", "application/json");
    if (req.method === "GET") {
      res.statusCode = boxes.has(path) ? 200 : 404;
      res.end(JSON.stringify(boxes.get(path) ?? { message: "not found" }));
      return;
    }
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString());
    writes.push([req.method, path, body]);
    if (req.method === "PUT") {
      res.end("{}");
      return;
    }
    const box = {
      box_id: "demo",
      name: body.name,
      network: body.network,
      privileged: false,
      status: "configured",
      image: "alpine:latest",
      cpus: 1,
      memory_mib: 512,
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-01T00:00:00Z",
    };
    boxes.set("/v1/boxes/demo", box);
    if (box.name) boxes.set("/v1/boxes/" + box.name, box);
    res.end(JSON.stringify(box));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const runtime = JsBoxlite.rest(
    new BoxliteRestOptions({
      url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    }),
  );
  const spec = { mode: "enabled" as const, allowNet: ["example.org"] };
  const options = (denyNet?: string[]) => ({
    image: "alpine:latest",
    network: { outbound: { ...spec, denyNet } },
  });
  try {
    const box = await runtime.create(options());
    const plain = { mode: "enabled", allow_net: ["example.org"] };
    expect(writes[0]).toEqual([
      "POST",
      "/v1/boxes",
      expect.objectContaining({ network: plain }),
    ]);
    await box.network.updateOutbound(spec);
    const path = "/v1/boxes/demo/network/outbound";
    expect(writes[1]).toEqual(["PUT", path, plain]);
    const denied = ["[2001:db8::1]:443"];
    const first = await runtime.getOrCreate(options(denied), "worker");
    expect(first.created).toBe(true);
    expect(writes[2]).toEqual([
      "POST",
      "/v1/boxes",
      expect.objectContaining({
        network: expect.objectContaining({
          outbound: { ...plain, deny_net: denied },
        }),
      }),
    ]);
    for (const rules of [["other.example.org"], []]) {
      const reused = await runtime.getOrCreate(options(rules), "worker");
      expect(reused.created).toBe(false);
      expect(reused.box.id).toBe(first.box.id);
      expect((await reused.box.info()).network?.outbound.denyNet).toEqual(
        denied,
      );
    }
    expect(writes).toHaveLength(3);
    for (const denyNet of [denied, []]) {
      await first.box.network.updateOutbound({ ...spec, denyNet });
      expect(writes.at(-1)).toEqual([
        "PUT",
        path,
        { ...plain, deny_net: denyNet },
      ]);
    }
    for (const invalid of [null, "bad", [null], [42], [""]]) {
      const denyNet = invalid as string[];
      await expect(async () =>
        runtime.create(options(denyNet)),
      ).rejects.toThrow();
      await expect(async () =>
        first.box.network.updateOutbound({ ...spec, denyNet }),
      ).rejects.toThrow();
    }
    expect(writes).toHaveLength(5);

    const simple = new SimpleBox({ ...options(denied), runtime });
    expect((await simple.getInfo()).network?.outbound.denyNet).toEqual(denied);
    await simple.network.updateOutbound({ ...spec, denyNet: [] });
    expect(writes.at(-1)).toEqual(["PUT", path, { ...plain, deny_net: [] }]);
  } finally {
    server.close();
  }
});
