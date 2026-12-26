/**
 * Unit tests for SkillBox message response timers (no native binary required).
 */

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("../lib/native.js", () => ({
  getJsBoxlite: () => ({ withDefaultConfig: () => ({}) }),
}));

import { SkillBox } from "../lib/skillbox.js";

interface SkillBoxInternals {
  _stdin: { writeString: (data: string) => Promise<void> } | null;
  _stdout: { next: () => Promise<string | null> } | null;
  _sendMessage: (content: string) => Promise<[string, string]>;
}

function makeBox(stdoutNext: () => Promise<string | null>): SkillBox {
  const box = new SkillBox({ oauthToken: "test-token" });
  const internals = box as unknown as SkillBoxInternals;
  internals._stdin = { writeString: async () => {} };
  internals._stdout = { next: stdoutNext };
  return box;
}

afterEach(() => {
  vi.useRealTimers();
});

describe("SkillBox._sendMessage response timers", () => {
  test("clears the response timer after a reply", async () => {
    vi.useFakeTimers();
    const box = makeBox(
      async () => JSON.stringify({ type: "result", result: "hello" }) + "\n",
    );
    const internals = box as unknown as SkillBoxInternals;

    const [text] = await internals._sendMessage("hi");

    expect(text).toBe("hello");
    expect(vi.getTimerCount()).toBe(0);
  });

  test("returns after the 120 second timeout with no pending timer", async () => {
    vi.useFakeTimers();
    const box = makeBox(() => new Promise<string | null>(() => {}));
    const internals = box as unknown as SkillBoxInternals;

    const pending = internals._sendMessage("hi");
    await vi.advanceTimersByTimeAsync(120_000);

    await expect(pending).resolves.toEqual(["", "default"]);
    expect(vi.getTimerCount()).toBe(0);
  });
});
