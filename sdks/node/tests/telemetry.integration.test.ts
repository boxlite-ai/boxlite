import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test, vi } from "vitest";
import { setTelemetryEnabled } from "../lib/index.js";

test("telemetry changes synchronously without creating a home", () => {
  const dir = mkdtempSync(join(tmpdir(), "boxlite-preference-"));
  const home = join(dir, "unused");
  vi.stubEnv("BOXLITE_HOME", home);
  try {
    for (const enabled of [false, true]) {
      expect(setTelemetryEnabled(enabled)).toBeUndefined();
      expect(existsSync(home)).toBe(false);
    }
  } finally {
    setTelemetryEnabled(false);
    vi.unstubAllEnvs();
    rmSync(dir, { recursive: true, force: true });
  }
});
