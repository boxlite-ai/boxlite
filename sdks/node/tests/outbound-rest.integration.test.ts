import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test } from "vitest";

test("outbound REST requests", async () => {
  const { JsBoxlite, BoxliteRestOptions, SimpleBox } =
    await import("../lib/index.js");
  const writes: unknown[] = [];
  const requests: string[] = [];
  const boxes = new Map<string, object>();
  const server = createServer(async (req, res) => {
    const path = req.url!;
    requests.push(`${req.method} ${path}`);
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
    const lookup = "/v1/boxes/worker";
    const original = boxes.get(lookup)!;
    const checkReuse = async (
      allowNet: string[],
      denyNet: string[] | undefined,
      details: object,
      reuse: boolean,
      error = /cannot verify outbound/,
    ) => {
      boxes.set(lookup, details);
      requests.length = 0;
      const result = runtime.getOrCreate(
        {
          image: "alpine:latest",
          network: { outbound: { ...spec, allowNet, denyNet } },
        },
        "worker",
      );
      if (reuse) {
        const reused = await result;
        expect(reused.created).toBe(false);
        expect(reused.box.id).toBe(first.box.id);
      } else {
        await expect(result).rejects.toThrow(error);
      }
      expect(requests).toEqual([`GET ${lookup}`]);
    };
    for (const rules of [denied, ["other.example.org"], []]) {
      await checkReuse(spec.allowNet, rules, original, rules === denied);
      expect((await first.box.info()).network?.outbound.denyNet).toEqual(
        denied,
      );
    }
    const many = Array.from({ length: 11 }, (_, i) => `host${i}.example.org`);
    const pairs = ["one.example.org", "two.example.org"];
    const cases: [string[], string[] | undefined, string[] | undefined][] = [
      [many.slice(0, 10), undefined, undefined],
      [many, undefined, undefined],
      [["api.example.org:8443"], undefined, []],
      [["2001:db8::1"], undefined, []],
      [[], [], undefined],
      [[], pairs, pairs],
    ];
    for (const [allows, denies, stored] of cases) {
      const policy = { mode: "enabled", allow_net: allows, deny_net: stored };
      const matching = { ...original, network: { outbound: policy } };
      const check = (changes: object, reuse = false) =>
        checkReuse(allows, denies, { ...matching, ...changes }, reuse);
      await check({}, true);
      await check({ network: {} }, allows.length === 10);
      if (allows.length === 10) continue;
      await check({ name: "other" });
      await check({ box_id: "worker" });
      await check({ box_id: "bad/id" });
      const mismatch = (change: object) =>
        check({ network: { outbound: { ...policy, ...change } } });
      await checkReuse(
        allows,
        denies,
        { ...matching, network: { outbound: { ...policy, mode: undefined } } },
        false,
        /missing field `mode`/,
      );
      await mismatch({ mode: "disabled" });
      if (stored?.length === 0) await mismatch({ deny_net: undefined });
      if (allows.length > 1)
        await mismatch({ allow_net: [...allows].reverse() });
      if (stored && stored.length > 1)
        await mismatch({ deny_net: [...stored].reverse() });
    }
    boxes.set(lookup, original);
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
