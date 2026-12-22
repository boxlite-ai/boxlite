/**
 * End-to-end full memory checkpoint export and cross-box restore via Node SDK.
 *
 * Node's `AdvancedBoxOptions` does not yet expose `kernel_path`, and Native VMM
 * cold boot requires an explicit `advanced.kernel`. This test therefore seeds
 * the initial Native Box with `boxlite create --vmm native --kernel ...` in an
 * isolated temp home directory (which persists `advanced.vmm = Native` and
 * `advanced.kernel` and releases the flock on exit), then opens the same home
 * directory via `new JsBoxlite({ homeDir, imageRegistries }, "custom-kernel")`
 * to drive start, live state setup, full memory export, import, restore, and
 * isolation checks.
 */

import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, test } from "vitest";
import { JsBoxlite, type JsBox, type JsImageRegistry } from "../lib/index.js";
import { testRegistries } from "./test-registries.js";

const DISK_SENTINEL_PATH = "/var/tmp/ckpt_disk_sentinel";
const RAM_MOUNT_PATH = "/dev/shm";
const RAM_SENTINEL_PATH = "/dev/shm/ckpt_ram_sentinel";
const PID_FILE = "/tmp/ckpt_pid";
const TICK_FILE = "/tmp/ckpt_tick";
const RESTORED_DISK_MARKER = "/var/tmp/ckpt_restored_only";
const RESTORED_RAM_MARKER = "/dev/shm/ckpt_ram_restored_only";
const SOURCE_DISK_MARKER = "/var/tmp/ckpt_source_only";
const SOURCE_RAM_MARKER = "/dev/shm/ckpt_ram_source_only";

const DISK_SENTINEL = "disk-sentinel-v1";
const RAM_SENTINEL = "ram-sentinel-v1";

const REPO_ROOT = fileURLToPath(new URL("../../..", import.meta.url));

function isExecutableFile(filePath: string): boolean {
  try {
    return (
      fs.statSync(filePath).isFile() &&
      (fs.accessSync(filePath, fs.constants.X_OK), true)
    );
  } catch {
    return false;
  }
}

function findBoxliteCli(): string | null {
  const candidates = [
    process.env.BOXLITE_CLI_BIN,
    path.join(REPO_ROOT, "target", "debug", "boxlite"),
    path.join(REPO_ROOT, "target", "release", "boxlite"),
  ];
  for (const candidate of candidates) {
    if (candidate && isExecutableFile(candidate)) {
      return candidate;
    }
  }
  const pathEnv = process.env.PATH ?? "";
  for (const dir of pathEnv.split(path.delimiter)) {
    if (!dir) continue;
    const candidate = path.join(dir, "boxlite");
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }
  return null;
}

function hasKvmAccess(): boolean {
  try {
    fs.accessSync("/dev/kvm", fs.constants.R_OK | fs.constants.W_OK);
    return true;
  } catch {
    return false;
  }
}

function getSkipReason(): string | null {
  if (process.platform !== "linux" || os.arch() !== "x64") {
    return `requires Linux x86_64 (got ${process.platform}/${os.arch()})`;
  }
  if (!hasKvmAccess()) {
    return "/dev/kvm is missing or not read/write accessible";
  }
  const kernel = process.env.VMM_KERNEL;
  if (!kernel) {
    return "VMM_KERNEL is not set";
  }
  try {
    if (!fs.statSync(kernel).isFile()) {
      return `VMM_KERNEL is not a file: ${kernel}`;
    }
  } catch {
    return `VMM_KERNEL does not exist: ${kernel}`;
  }
  if (!findBoxliteCli()) {
    return "boxlite CLI binary not found (checked BOXLITE_CLI_BIN, target/debug/boxlite, target/release/boxlite, and PATH)";
  }
  return null;
}

async function collectStream(stream: {
  next(): Promise<string | null>;
}): Promise<string> {
  let output = "";
  while (true) {
    const chunk = await stream.next();
    if (chunk === null) break;
    output += chunk;
  }
  return output;
}

async function shellOutput(bx: JsBox, script: string): Promise<string> {
  const execution = await bx.exec("sh", ["-c", script]);
  const [stdoutStream, stderrStream] = await Promise.all([
    execution.stdout(),
    execution.stderr(),
  ]);
  const [stdout, stderr] = await Promise.all([
    collectStream(stdoutStream),
    collectStream(stderrStream),
  ]);
  const result = await execution.wait();
  expect(
    result.exitCode,
    `script failed (exit ${result.exitCode}): ${script}\nstdout: ${stdout}\nstderr: ${stderr}\nerror: ${result.errorMessage ?? ""}`,
  ).toBe(0);
  return stdout;
}

function workerLivenessScript(pid: number): string {
  return (
    `stat_line=$(cat /proc/${pid}/stat) && ` +
    "state=${stat_line##*) } && " +
    "state=${state%% *} && " +
    'test -n "$state" && test "$state" != "Z" && ' +
    `cmdline=$(tr '\\0' ' ' < /proc/${pid}/cmdline) && ` +
    `case "$cmdline" in *${PID_FILE}*${TICK_FILE}*) printf '%s' "$state" ;; ` +
    '*) echo "unexpected cmdline: $cmdline"; exit 1 ;; esac'
  );
}

function seedNativeBox(
  cliPath: string,
  homeDir: string,
  kernelPath: string,
  name: string,
  configPath: string | null,
): void {
  const args = ["--home", homeDir];
  if (configPath !== null) {
    args.push("--config", configPath);
  }
  args.push(
    "create",
    "--vmm",
    "native",
    "--kernel",
    kernelPath,
    "--name",
    name,
    "alpine:latest",
  );
  execFileSync(cliPath, args, {
    env: {
      ...process.env,
      BOXLITE_EXPERIMENTAL: "custom-kernel",
    },
    stdio: "pipe",
  });
}

const skipReason = getSkipReason();

describe.skipIf(skipReason !== null)(
  `full checkpoint E2E${skipReason ? ` (${skipReason})` : ""}`,
  { timeout: 120_000 },
  () => {
    test("exports full memory checkpoint and restores into an isolated box", async () => {
      const cliPath = findBoxliteCli();
      const kernelPath = process.env.VMM_KERNEL;
      if (!cliPath || !kernelPath) {
        throw new Error("checkpoint E2E prerequisites disappeared after guard");
      }

      // Use /tmp/ to keep Unix socket paths under SUN_LEN.
      const tmpDir = fs.mkdtempSync("/tmp/boxlite-node-ckpt-");
      const homeDir = path.join(tmpDir, "home");
      const exportDir = path.join(tmpDir, "export");
      fs.mkdirSync(homeDir, { recursive: true });
      fs.mkdirSync(exportDir, { recursive: true });

      let configPath: string | null = null;
      const localRegistry = process.env.BOXLITE_TEST_REGISTRY;
      if (localRegistry) {
        configPath = path.join(tmpDir, "config.json");
        fs.writeFileSync(
          configPath,
          JSON.stringify({
            image_registries: [
              { host: localRegistry, transport: "http", search: true },
            ],
          }),
          "utf8",
        );
      }

      let runtime: ReturnType<typeof JsBoxlite.withDefaultConfig> | null = null;
      let source: JsBox | null = null;
      let restored: JsBox | null = null;
      try {
        seedNativeBox(cliPath, homeDir, kernelPath, "source-box", configPath);

        runtime = new JsBoxlite(
          {
            homeDir,
            imageRegistries: testRegistries() as JsImageRegistry[],
          },
          "custom-kernel",
        );

        // 1. Open and start the seeded Native VMM source box.
        source = await runtime.get("source-box");
        expect(
          source,
          "seeded source-box must exist in shared home",
        ).not.toBeNull();
        const sourceBox = source!;
        await sourceBox.start();
        const sourceInfo = await sourceBox.info();
        expect(sourceInfo.state.status).toBe("running");
        expect(sourceInfo.state.running).toBe(true);
        if (sourceInfo.vmm !== undefined) {
          expect(sourceInfo.vmm).toBe("native");
        }

        // 2. Confirm /dev/shm is tmpfs and establish disk, RAM, and live tick state.
        const ramMountCheck =
          "found=0; " +
          "while read -r _ mnt fstype _; do " +
          `  if [ "$mnt" = "${RAM_MOUNT_PATH}" ] && [ "$fstype" = "tmpfs" ]; then ` +
          "    found=1; break; " +
          "  fi; " +
          "done < /proc/mounts; " +
          'test "$found" -eq 1';
        await shellOutput(sourceBox, ramMountCheck);

        const setupScript =
          `printf '%s' '${DISK_SENTINEL}' > ${DISK_SENTINEL_PATH} && sync && ` +
          `printf '%s' '${RAM_SENTINEL}' > ${RAM_SENTINEL_PATH} && ` +
          `sh -c 'echo $$ > ${PID_FILE}; i=0; while true; do ` +
          `i=$((i+1)); echo "$i" > ${TICK_FILE}.tmp && mv ${TICK_FILE}.tmp ${TICK_FILE}; ` +
          "sleep 0.2; done' " +
          "</dev/null >/dev/null 2>&1 &";
        await shellOutput(sourceBox, setupScript);

        const waitScript =
          'i=0; while [ "$i" -lt 50 ]; do ' +
          `  if [ -s ${PID_FILE} ] && [ -s ${TICK_FILE} ]; then ` +
          `    pid=$(cat ${PID_FILE}); tick=$(cat ${TICK_FILE}); ` +
          '    if [ -d "/proc/$pid" ] && [ "$tick" -ge 2 ]; then ' +
          '      printf \'%s %s\' "$pid" "$tick"; exit 0; ' +
          "    fi; " +
          "  fi; " +
          "  i=$((i+1)); sleep 0.1; " +
          "done; " +
          "exit 1";
        const snapshotState = await shellOutput(sourceBox, waitScript);
        const [pidStr, tickStr] = snapshotState.trim().split(/\s+/);
        const srcPid = Number.parseInt(pidStr, 10);
        const tickBeforeExport = Number.parseInt(tickStr, 10);
        expect(tickBeforeExport).toBeGreaterThanOrEqual(2);

        const srcState = (
          await shellOutput(sourceBox, workerLivenessScript(srcPid))
        ).trim();
        expect(srcState).not.toBe("Z");

        // 3. Export a full memory checkpoint while source keeps running.
        const archivePath = await sourceBox.export(exportDir, {
          includeMemory: true,
        });
        const archiveStat = fs.statSync(archivePath);
        expect(archiveStat.isFile()).toBe(true);
        expect(archiveStat.size).toBeGreaterThan(0);
        expect(archivePath.endsWith(".boxlite")).toBe(true);

        const sourceAfterExport = await sourceBox.info();
        expect(sourceAfterExport.state.status).toBe("running");
        const srcStateAfter = (
          await shellOutput(sourceBox, workerLivenessScript(srcPid))
        ).trim();
        expect(srcStateAfter).not.toBe("Z");

        // 4. Import into a new box and start it from the memory checkpoint.
        restored = await runtime.importBox(archivePath, "restored-box");
        expect(restored.id).not.toBe(sourceBox.id);
        await restored.start();
        const restoredInfo = await restored.info();
        expect(restoredInfo.name).toBe("restored-box");
        expect(restoredInfo.state.status).toBe("running");
        expect(restoredInfo.state.running).toBe(true);

        // 5. Verify live PID, RAM/disk sentinels, and post-restore tick advancement.
        const restoredState = (
          await shellOutput(restored, workerLivenessScript(srcPid))
        ).trim();
        expect(restoredState).not.toBe("Z");
        const restoredPid = Number.parseInt(
          (await shellOutput(restored, `cat ${PID_FILE}`)).trim(),
          10,
        );
        expect(restoredPid).toBe(srcPid);

        expect(await shellOutput(restored, `cat ${RAM_SENTINEL_PATH}`)).toBe(
          RAM_SENTINEL,
        );
        expect(await shellOutput(restored, `cat ${DISK_SENTINEL_PATH}`)).toBe(
          DISK_SENTINEL,
        );

        const postRestoreTickBase = Number.parseInt(
          (await shellOutput(restored, `cat ${TICK_FILE}`)).trim(),
          10,
        );
        expect(postRestoreTickBase).toBeGreaterThanOrEqual(tickBeforeExport);

        const tickAdvanceScript =
          'i=0; while [ "$i" -lt 50 ]; do ' +
          `  tick=$(cat ${TICK_FILE}); ` +
          `  if [ "$tick" -gt ${postRestoreTickBase} ]; then ` +
          "    printf '%s' \"$tick\"; exit 0; " +
          "  fi; " +
          "  i=$((i+1)); sleep 0.1; " +
          "done; " +
          "exit 1";
        const tickAfterRestore = Number.parseInt(
          (await shellOutput(restored, tickAdvanceScript)).trim(),
          10,
        );
        expect(tickAfterRestore).toBeGreaterThan(postRestoreTickBase);

        // 6. Verify bidirectional disk and RAM isolation between source and restored.
        await shellOutput(
          restored,
          `printf 'restored-only' > ${RESTORED_DISK_MARKER} && sync && ` +
            `printf 'restored-only' > ${RESTORED_RAM_MARKER}`,
        );
        const sourceIsolation = await shellOutput(
          sourceBox,
          `test ! -e ${RESTORED_DISK_MARKER} && ` +
            `test ! -e ${RESTORED_RAM_MARKER} && ` +
            `cat ${DISK_SENTINEL_PATH}`,
        );
        expect(sourceIsolation).toBe(DISK_SENTINEL);

        await shellOutput(
          sourceBox,
          `printf 'source-only' > ${SOURCE_DISK_MARKER} && sync && ` +
            `printf 'source-only' > ${SOURCE_RAM_MARKER}`,
        );
        const restoredIsolation = await shellOutput(
          restored,
          `test ! -e ${SOURCE_DISK_MARKER} && ` +
            `test ! -e ${SOURCE_RAM_MARKER} && ` +
            `cat ${DISK_SENTINEL_PATH}`,
        );
        expect(restoredIsolation).toBe(DISK_SENTINEL);
      } finally {
        for (const bx of [restored, source]) {
          if (bx !== null) {
            try {
              await bx.stop();
            } catch {
              // Ignore cleanup errors.
            }
            if (runtime !== null) {
              try {
                await runtime.remove(bx.id, true);
              } catch {
                // Ignore cleanup errors.
              }
            }
          }
        }
        if (runtime !== null) {
          try {
            await runtime.shutdown();
          } catch {
            // Ignore cleanup errors.
          }
        }
        fs.rmSync(tmpDir, { recursive: true, force: true });
      }
    });
  },
);
