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
