import type { SyncExecResult } from "../../lib/exec.js";
import type { JsBox, JsExecution } from "../../lib/native-contracts.js";

declare const box: JsBox;
declare const flag: boolean;

type Equal<A, B> = [A, B] extends [B, A] ? true : never;

// Calls written before `sync` existed keep resolving to a live execution.
export const minimal: Promise<JsExecution> = box.exec("ls");
export const full: Promise<JsExecution> = box.exec(
  "ls",
  ["-l"],
  [["K", "V"]],
  flag,
  "nobody",
  5,
  "/tmp",
);
export const inferred: Equal<
  ReturnType<JsBox["exec"]>,
  Promise<JsExecution>
> = true;

export const finished: Promise<SyncExecResult> = box.exec(
  "ls",
  [],
  null,
  false,
  null,
  5,
  null,
  true,
  4096,
);

// @ts-expect-error A sync command cannot use a TTY.
void box.exec("ls", [], null, true, null, 5, null, true);
// @ts-expect-error The output limit requires sync.
void box.exec("ls", [], null, false, null, 5, null, false, 4096);
