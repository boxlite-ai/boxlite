import { existsSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";

const nativeDirectory = new URL("../native/", import.meta.url);
const nativeBuilt =
  existsSync(nativeDirectory) &&
  readdirSync(nativeDirectory).some((file) => file.endsWith(".node"));

test("store creation requires hosts without narrowing inline options", async () => {
  const ts = await import("typescript");
  const fixture = new URL("./fixtures/secret-create.ts", import.meta.url);
  const program = ts.createProgram([fileURLToPath(fixture)], {
    module: ts.ModuleKind.NodeNext,
    target: ts.ScriptTarget.ES2020,
    strict: true,
    skipLibCheck: true,
    noEmit: true,
  });
  expect(ts.getPreEmitDiagnostics(program).map((d) => d.messageText)).toEqual(
    [],
  );
});

describe.skipIf(!nativeBuilt)("secret headers native boundary", () => {
  test("secret access without credentials reports a configuration error", async () => {
    const { JsBoxlite, BoxliteRestOptions } = await import("../lib/index.js");
    const runtime = JsBoxlite.rest(
      new BoxliteRestOptions({ url: "http://127.0.0.1" }),
    );
    try {
      expect(() => runtime.secrets).toThrow(
        expect.objectContaining({ code: "config_error" }),
      );
    } finally {
      runtime.close();
    }
  });

  test.each([
    ["invalid UUID", 0, "invalid_argument"],
    ["duplicate name", 409, "already_exists"],
    ["list denied", 403, "config_error"],
    ["secret in use", 409, "invalid_state"],
    ["URL as host", 0, "invalid_argument"],
  ] as const)(
    "organization secrets report %s",
    async (scenario, status, code) => {
      const { ApiKeyCredential, JsBoxlite, BoxliteRestOptions, errorCode } =
        await import("../lib/index.js");
      const value = "synthetic-secret";
      const urlHost = "https://api.example.org/path";
      const requests: string[] = [];
      const server = createServer((req, res) => {
        requests.push(`${req.method} ${req.url}`);
        res.writeHead(status || 400).end(JSON.stringify({ message: value }));
      });
      await new Promise<void>((resolve) =>
        server.listen(0, "127.0.0.1", resolve),
      );
      const runtime = JsBoxlite.rest(
        new BoxliteRestOptions({
          url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
          credential: new ApiKeyCredential("test-token"),
        }),
      );
      try {
        const secrets = runtime.secrets;
        const operation = () => {
          switch (scenario) {
            case "invalid UUID":
              return secrets.remove("../boxes");
            case "list denied":
              return secrets.list();
            case "secret in use":
              return secrets.remove("00000000-0000-4000-8000-000000000001");
            default:
              return secrets.create({
                name: "bot",
                hosts: [
                  scenario === "URL as host" ? urlHost : "api.example.org",
                ],
                headers: { Authorization: "Bearer {value}" },
                value,
              });
          }
        };
        const result = operation();
        await expect(result).rejects.not.toThrow(value);
        await expect(result).rejects.not.toThrow(urlHost);
        expect(requests).toHaveLength(status ? 1 : 0);
        await expect(result).rejects.toMatchObject({ code });
        const error = await result.catch((err) => err);
        error.message = "Application-specific message";
        expect(errorCode(error)).toBe(code);
      } finally {
        runtime.close();
        server.closeAllConnections();
        await new Promise<void>((resolve) => server.close(() => resolve()));
      }
    },
  );

  test("organization secrets use authenticated requests and return metadata", async () => {
    const { ApiKeyCredential, JsBoxlite, BoxliteRestOptions } =
      await import("../lib/index.js");
    const identity = {
      id: "00000000-0000-4000-8000-000000000001",
      name: "bot",
    };
    const policy = {
      hosts: ["api.example.com"],
      headers: { Authorization: "Bearer {value}" },
      placeholder: "guest-placeholder",
    };
    const secret = { ...policy, name: "bot", value: "dummy-value" };
    const requests: string[] = [];
    const bodies: unknown[] = [];
    const server = createServer(async (req, res) => {
      const route = `${req.method} ${req.url}`;
      requests.push(route);
      if (req.headers.authorization !== "Bearer test-token") {
        res.writeHead(401).end();
        return;
      }
      res.setHeader("Content-Type", "application/json");
      switch (route) {
        case "POST /v1/secrets": {
          const chunks = [];
          for await (const chunk of req) chunks.push(chunk);
          bodies.push(JSON.parse(Buffer.concat(chunks).toString()));
          if (bodies.length === 1) {
            res.writeHead(201).end(JSON.stringify(identity));
          } else {
            res.writeHead(409).end(JSON.stringify({ message: secret.value }));
          }
          break;
        }
        case "GET /v1/secrets":
          res.end(JSON.stringify({ secrets: [{ ...identity, ...policy }] }));
          break;
        case `DELETE /v1/secrets/${identity.id}`:
          res.writeHead(204).end();
          break;
        default:
          res.writeHead(404).end();
      }
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const runtime = JsBoxlite.rest(
      new BoxliteRestOptions({
        url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
        credential: new ApiKeyCredential("test-token"),
        pathPrefix: "boxes-only",
      }),
    );
    try {
      const secrets = runtime.secrets;
      await expect(secrets.remove("../boxes")).rejects.toThrow(/UUID/);
      await expect(
        secrets.create({ ...secret, headers: ["{value}"] as any }),
      ).rejects.toThrow(/headers/);
      const mixed = { ...secret, secret: "bot" };
      await expect(secrets.create(mixed)).rejects.toThrow(/inline/);
      expect(requests).toEqual([]);

      const saved = await secrets.create(secret);
      expect(saved).toEqual(identity);
      expect(bodies).toEqual([secret]);
      expect(await secrets.list()).toEqual([{ ...identity, ...policy }]);
      await secrets.remove(saved.id);
      expect(requests).toEqual([
        "POST /v1/secrets",
        "GET /v1/secrets",
        `DELETE /v1/secrets/${identity.id}`,
      ]);
      const conflict = secrets.create(secret);
      await expect(conflict).rejects.toThrow(/409/);
      await expect(conflict).rejects.not.toThrow(secret.value);
    } finally {
      runtime.close();
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  test("secret headers survive the REST request", async () => {
    const { JsBoxlite, BoxliteRestOptions } = await import("../lib/index.js");
    const requests: Record<string, any>[] = [];
    const metadata: unknown[] = [];
    const server = createServer(async (request, response) => {
      metadata.push([
        request.method,
        request.url,
        request.headers["content-type"],
      ]);
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      requests.push(JSON.parse(Buffer.concat(chunks).toString()));
      response.writeHead(200, { "Content-Type": "application/json" });
      response.end(
        JSON.stringify({
          box_id: "secret-test",
          name: null,
          status: "configured",
          created_at: "2026-01-01T00:00:00Z",
          updated_at: "2026-01-01T00:00:00Z",
          pid: null,
          image: "alpine:latest",
          cpus: 1,
          memory_mib: 512,
        }),
      );
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const runtime = JsBoxlite.rest(
      new BoxliteRestOptions({
        url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
      }),
    );
    const templates = { Authorization: "Bot {value}", "X-Key": "{value}" };
    try {
      for (const headers of [{ Authorization: "Bearer {value}" }, templates]) {
        const secret = {
          name: "bot",
          value: "token",
          hosts: ["api.example.com"],
          ...(headers === undefined ? {} : { headers }),
        };
        await runtime.create({ image: "alpine:latest", secrets: [secret] });
      }
      expect(requests).toHaveLength(2);
      expect(metadata).toEqual(
        Array(2).fill(["POST", "/v1/boxes", "application/json"]),
      );
      expect(requests[0].secrets[0].headers).toEqual({
        Authorization: "Bearer {value}",
      });
      expect(requests[1].secrets[0].headers).toEqual(templates);
      delete requests[0].secrets[0].headers;
      delete requests[1].secrets[0].headers;
      expect(requests[1]).toEqual(requests[0]);
      const ref = { secret: "openai" };
      const inline = {
        name: "bot",
        value: "token",
        hosts: ["api.example.com"],
        headers: templates,
      };
      await runtime.create({ image: "alpine:latest", secrets: [ref, inline] });
      expect(requests.at(-1)?.secrets).toEqual([
        ref,
        { ...inline, placeholder: "<BOXLITE_SECRET:bot>" },
      ]);
      await runtime.create({ image: "alpine:latest", secrets: [ref] });
      expect(requests.at(-1)?.secrets).toEqual([ref]);
      await expect(
        runtime.create({
          image: "alpine:latest",
          secrets: [{ ...ref, ...inline }],
        }),
      ).rejects.toThrow(/only/);
    } finally {
      runtime.close();
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  test.each([{}, "", ["{value}"], { "Bad Header": "{value}" }])(
    "secret headers reject invalid input %j",
    async (headers) => {
      const { JsBoxlite } = await import("../lib/index.js");
      const home = mkdtempSync("/tmp/boxlite-headers-node-");
      const rootfs = mkdtempSync("/tmp/boxlite-headers-rootfs-");
      const runtime = new JsBoxlite({ homeDir: home });
      try {
        const secret = {
          name: "bad",
          value: "token",
          hosts: ["api.example.com"],
          headers,
        };
        await expect(async () => {
          await runtime.create({
            rootfsPath: rootfs,
            secrets: [secret as any],
          });
        }).rejects.toThrow(/header/i);
      } finally {
        runtime.close();
        rmSync(home, { recursive: true, force: true });
        rmSync(rootfs, { recursive: true, force: true });
      }
    },
  );
});
