import { describe, expect, test } from "vitest";
import { SimpleBox } from "../lib/simplebox.js";

class InventoryBox extends SimpleBox {
  nativeBox() {
    return this._ensureBox();
  }
}

describe("execution inventory integration", { timeout: 120_000 }, () => {
  test("native and convenience inventory share canonical guest IDs", async () => {
    const box = new InventoryBox({ image: "alpine:latest" });
    try {
      const native = await box.nativeBox();
      const before = await native.info();
      await expect(native.executions().list()).resolves.toEqual([]);
      expect((await native.info()).state.status).toBe(before.state.status);
      await native.start();
      const execution = await native.exec("sleep", ["300"], undefined, true);
      const id = await execution.id();
      const inventory = await box.executions().list();
      expect(
        inventory.some(
          (info) => info.isMainSession && info.status === "running",
        ),
      ).toBe(true);
      const info = inventory.find((item) => item.executionId === id);
      expect(info).toMatchObject({
        executionId: id,
        argv: ["sleep", "300"],
        tty: true,
        isMainSession: false,
        status: "running",
      });
      expect(info!.startedAt).toBeGreaterThan(0);
      const control = await box.executions().get(id);
      await control.kill();
      await control.wait();
      const completed = (await native.executions().list()).find(
        (item) => item.executionId === id,
      );
      expect(completed).toEqual({ ...info, status: "completed" });
    } finally {
      await box.stop();
    }
  });
  test("recovers the listed main session's output", async () => {
    const box = new InventoryBox({
      image: "alpine:latest",
      autoRemove: false,
      cmd: [
        "sh",
        "-c",
        "while true; do echo recovered-wrapper; sleep 0.1; done",
      ],
    });
    try {
      const native = await box.nativeBox();
      await native.start();
      const main = (await box.executions().list()).find(
        (info) => info.isMainSession,
      )!;
      const reader = await box.executions().attach(main.executionId, false);
      const stdout = await reader.stdout();
      let text = "";
      while (!text.includes("recovered-wrapper")) {
        const chunk = await stdout.next();
        if (chunk === null) break;
        text += chunk;
      }
      expect(text).toContain("recovered-wrapper");
      const control = await box.executions().get(main.executionId);
      await control.kill();
      await control.wait();
      // Until the guest's shutdown clears its registry, the killed main
      // session stays listed as completed rather than running.
      const mainStatuses = (await box.executions().list())
        .filter((info) => info.executionId === main.executionId)
        .map((info) => info.status);
      expect(mainStatuses.length === 0 || mainStatuses[0] === "completed").toBe(
        true,
      );
    } finally {
      await box.stop();
    }
  });
});
