import assert from "node:assert/strict";
import { registerHooks } from "node:module";

// Load the real SimpleBox source without building the native addon.
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "./native.js" && context.parentURL?.endsWith("/lib/simplebox.ts")) {
      return {
        shortCircuit: true,
        url: "data:text/javascript,export function getJsBoxlite(){throw Error('unexpected runtime lookup')}",
      };
    }
    return next(specifier, context);
  },
});
const { SimpleBox } = await import("../../sdks/node/lib/simplebox.ts");

function stream(...chunks) {
  return { next: async () => chunks.shift() ?? null };
}

async function check(failure) {
  const events = [];
  const box = Object.create(SimpleBox.prototype);
  box._box = {
    async exec() {
      events.push("submit");
      return {
        stdin: async () => ({ close: async () => events.push("close") }),
        stdout: async () => stream("a", "b"),
        stderr: async () => stream("a", "b\n"),
        async wait() {
          events.push("wait");
          if (failure) throw failure;
          return { exitCode: 7 };
        },
      };
    },
  };
  if (failure) {
    await assert.rejects(box.exec("command"), (error) => error === failure);
    console.log("CONFORMANCE wait.node pass");
  } else {
    const { exitCode, stdout, stderr } = await box.exec("command");
    assert.deepEqual([exitCode, stdout, stderr], [7, "ab", "ab\n"]);
    console.log("CONFORMANCE chunks.node pass");
  }
  const closed = events.includes("close");
  assert.deepEqual(events, closed ? ["submit", "close", "wait"] : ["submit", "wait"]);
  return closed;
}

const closed = await check(null);
assert.equal(await check(new Error("lost result")), closed);
console.log(`CONFORMANCE stdin.node ${closed ? "pass" : "open"}`);
