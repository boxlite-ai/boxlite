import { describe, expect, test, vi } from "vitest";

vi.mock("../lib/native.js", () => ({
  getJsBoxlite: () => ({
    withDefaultConfig: () => ({
      create: async () => ({ id: "unused" }),
      getOrCreate: async () => ({ box: { id: "unused" }, created: false }),
    }),
  }),
}));

describe("SimpleBox.metrics", () => {
  test("throws without starting the box when not yet started", async () => {
    const { SimpleBox } = await import("../lib/simplebox.js");
    const createBox = vi.fn();
    const box = new SimpleBox({
      image: "alpine",
      runtime: { create: createBox } as never,
    });

    await expect(box.metrics()).rejects.toThrow(/Box not started/);
    expect(createBox).not.toHaveBeenCalled();
  });

  test("forwards metrics call to the started underlying box", async () => {
    const { SimpleBox } = await import("../lib/simplebox.js");
    const sample = { cpuPercent: 12.5, memoryBytes: 1024 };
    const metricsFn = vi.fn().mockResolvedValue(sample);
    const box = new SimpleBox({ image: "alpine" }) as SimpleBox & {
      _box: { metrics: typeof metricsFn };
    };
    box._box = { metrics: metricsFn };

    await expect(box.metrics()).resolves.toEqual(sample);
    expect(metricsFn).toHaveBeenCalledOnce();
  });
});
