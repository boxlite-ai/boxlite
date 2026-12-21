import { expect, test, vi } from "vitest";
import { CodeBox } from "../lib/codebox.js";

test("runScript counts one outer call and restores scope after errors", async () => {
  const keys: string[] = [];
  const box = Object.assign(Object.create(CodeBox.prototype), {
    _runtime: { _recordUsage: (key: string) => keys.push(key) },
    exec: vi.fn().mockResolvedValue({ stdout: "ok", stderr: "", exitCode: 0 }),
  });
  await expect(box.runScript("missing-file")).rejects.toThrow();
  await box.runScript("package.json");
  await box.run("pass");
  expect(keys).toEqual(["sdk.codebox.run_script", "sdk.codebox.run"]);
});
