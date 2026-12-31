import type { Boxlite, Secret } from "../../lib/index.js";

declare const runtime: Boxlite;
const inline: Secret = {
  name: "bot",
  value: "dummy",
  headers: { Authorization: "Bearer {value}" },
};

runtime.create({ image: "alpine", secrets: [inline] });
runtime.secrets.create({ ...inline, hosts: ["api.example.org"] });
// @ts-expect-error Storing an organization secret requires explicit hosts.
runtime.secrets.create(inline);

const registry = runtime.outboundProxies();
const endpoint = "https://proxy.example";
registry.create("office", endpoint);
registry.create("office", endpoint, null);
registry.create("office", endpoint, { username: "user", password: "fixture" });
// @ts-expect-error A supplied login needs both fields.
registry.create("office", endpoint, { username: "user" });
// @ts-expect-error Updates use clearCredential to remove credentials.
registry.update("office", { registrationId: "id", credential: null });
