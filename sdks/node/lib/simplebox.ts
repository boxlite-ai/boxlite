import type { SocketAddress as NativeSocketAddress } from "node:net";
/**
 * SimpleBox - Foundation for specialized container types.
 *
 * Provides common functionality for all specialized boxes (CodeBox, BrowserBox, etc.)
 * This class encapsulates common patterns:
 * 1. Automatic runtime lifecycle management
 * 2. Command execution with output collection
 * 3. Try/finally cleanup patterns
 */

import type { CopyOptions } from "./copy.js";
import type { ExecOptions, ExecResult } from "./exec.js";
import { getJsBoxlite } from "./native.js";
import type { Agents } from "./agents.js";
import type {
  BoxVmm,
  JsBox,
  JsBoxInfo,
  JsBoxResources,
  JsResizeOptions,
  JsBoxOptions,
  ExecutionInfo,
  JsSshAccount,
  JsSshCaConfig,
  JsSshConfig,
  JsSshStatus,
  MountHandle,
  JsVolumeSpec,
  NativeBoxConnection,
  NativeBoxTunnel,
  NativeTunnelForwarder,
  SocketAddress,
  TunnelOptions,
  JsExecStderr,
  JsExecStdout,
  JsExecution,
} from "./native-contracts.js";

export type {
  BoxVmm,
  SocketAddress,
  TunnelOptions,
} from "./native-contracts.js";

export type SshCaConfig = JsSshCaConfig;
export type SshAccount = JsSshAccount;
export type SshConfig = JsSshConfig;
export type SshStatus = JsSshStatus;

type BoxLike = Omit<JsBox, "network"> & {
  readonly network: {
    updateInbound(spec: InboundNetworkSpec): Promise<void>;
    updateOutbound(spec: OutboundNetworkSpec): Promise<void>;
    tunnel(
      target: NativeSocketAddress,
      options?: TunnelOptions,
    ): Promise<NativeBoxTunnel>;
    revokeTunnel(port: number): Promise<void>;
  };
};

interface BoxRuntime {
  create(options: JsBoxOptions, name?: string | null): Promise<BoxLike>;
  getOrCreate(
    options: JsBoxOptions,
    name?: string | null,
  ): Promise<{ readonly created: boolean; readonly box: BoxLike }>;
}

/**
 * Security isolation options for a box.
 */
export interface SecurityOptions {
  /** Enable jailer isolation (Linux/macOS). */
  jailerEnabled?: boolean;

  /** Enable seccomp syscall filtering (Linux only). */
  seccompEnabled?: boolean;

  /**
   * Maximum number of open file descriptors.
   */
  maxOpenFiles?: number;

  /**
   * Maximum file size in bytes.
   */
  maxFileSize?: number;

  /**
   * Maximum number of processes.
   */
  maxProcesses?: number;

  /**
   * Maximum virtual memory in bytes.
   */
  maxMemory?: number;

  /**
   * Maximum CPU time in seconds.
   */
  maxCpuTime?: number;

  /** Enable network access in sandbox (macOS only). */
  networkEnabled?: boolean;

  /** Close inherited file descriptors. */
  closeFds?: boolean;
}

/**
 * Secret injected into an outbound HTTPS request header.
 */
export interface Secret {
  /** Human-readable name for the secret. */
  name: string;

  /** Real secret value. Never enters the guest VM. */
  value: string;

  /** Hosts that receive the secret. Required at create, at least one host. */
  hosts?: string[];

  /** Placeholder exposed to guest code. */
  placeholder?: string;

  /** Required, non-empty header-name to template map. */
  headers: Record<string, string>;
}

/**
 * Structured network configuration for a box.
 */
export interface NetworkSpec {
  /** Outbound guest network policy. */
  outbound?: OutboundNetworkSpec;

  /** Inbound service access policy. */
  inbound?: InboundNetworkSpec;

  /**
   * @deprecated Use `outbound.mode`. Accepted as a legacy alias; supplying it
   * together with `outbound` is rejected.
   */
  mode?: "enabled" | "disabled";

  /**
   * @deprecated Use `outbound.allowNet`. Accepted as a legacy alias.
   */
  allowNet?: string[];
}

export interface OutboundNetworkSpec {
  /** Network mode. */
  mode: "enabled" | "disabled";

  /** Outbound allowlist when network is enabled. */
  allowNet?: string[];
  /** Overrides allowed destinations. Pass [] to clear saved denials. */
  denyNet?: string[];
}

export interface InboundNetworkSpec {
  /** Inbound mode: "enabled" (subject to the tunnel policy) or "disabled" (unreachable from outside). */
  mode: "enabled" | "disabled";
  /**
   * Not supported yet: a non-empty value is rejected. Exists for shape
   * symmetry with the outbound spec; inbound access follows `mode` alone.
   */
  allowNet?: string[];
}

const MAX_SAFE_U64_NUMBER = Number.MAX_SAFE_INTEGER;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function assertNetworkSpecShape(value: unknown): void {
  if (value === undefined || value === null) {
    return;
  }
  if (!isRecord(value)) {
    throw new TypeError(
      "SimpleBoxOptions.network must be an object. Use network: { outbound, inbound }.",
    );
  }
  // The pre-split shape was `{ mode, allowNet }`, which configured the
  // outbound direction. Still accepted; mixing it with `outbound` is not,
  // because there would be no single answer for what outbound should be.
  const hasLegacyFields = "mode" in value || "allowNet" in value;
  if ("denyNet" in value || "deny_net" in value || "allow_net" in value) {
    throw new TypeError(
      "Use network.outbound.allowNet and network.outbound.denyNet.",
    );
  }
  if (hasLegacyFields && "outbound" in value) {
    throw new TypeError(
      "SimpleBoxOptions.network cannot mix outbound with the deprecated mode/allowNet. Use network: { outbound: { mode, allowNet }, inbound }.",
    );
  }
  if (!hasLegacyFields && !("outbound" in value) && !("inbound" in value)) {
    throw new TypeError(
      "SimpleBoxOptions.network must include outbound or inbound.",
    );
  }
  if ("mode" in value && typeof value.mode !== "string") {
    throw new TypeError(
      'SimpleBoxOptions.network.mode must be "enabled" or "disabled".',
    );
  }
  if ("allowNet" in value && !Array.isArray(value.allowNet)) {
    throw new TypeError("SimpleBoxOptions.network.allowNet must be an array.");
  }
  // `mode` is required on each supplied direction. Without this check an
  // empty `{}` passes here and only fails later, inside lazy native
  // creation, with a napi deserialization error that does not name the
  // field the caller got wrong.
  for (const direction of ["outbound", "inbound"] as const) {
    if (!(direction in value)) {
      continue;
    }
    const policy = value[direction];
    if (!isRecord(policy)) {
      throw new TypeError(
        `SimpleBoxOptions.network.${direction} must be an object.`,
      );
    }
    validatePolicyFields(policy, direction);
    if (typeof policy.mode !== "string") {
      throw new TypeError(
        `SimpleBoxOptions.network.${direction}.mode is required and must be "enabled" or "disabled".`,
      );
    }
  }
}

function normalizeU64Limit(
  value: number | undefined,
  field: string,
): number | undefined {
  if (value === undefined) {
    return undefined;
  }

  if (!Number.isFinite(value)) {
    throw new TypeError(
      `Invalid security option \`${field}\`: number must be finite`,
    );
  }

  if (!Number.isInteger(value)) {
    throw new TypeError(
      `Invalid security option \`${field}\`: number must be an integer`,
    );
  }

  if (value < 0) {
    throw new TypeError(
      `Invalid security option \`${field}\`: number must be >= 0`,
    );
  }

  if (!Number.isSafeInteger(value) || value > MAX_SAFE_U64_NUMBER) {
    throw new TypeError(
      `Invalid security option \`${field}\`: number exceeds Number.MAX_SAFE_INTEGER`,
    );
  }

  return value;
}

function normalizeSecurityOptions(
  security: SecurityOptions | undefined,
): SecurityOptions | undefined {
  if (!security) {
    return undefined;
  }

  return {
    jailerEnabled: security.jailerEnabled,
    seccompEnabled: security.seccompEnabled,
    maxOpenFiles: normalizeU64Limit(
      security.maxOpenFiles,
      "security.maxOpenFiles",
    ),
    maxFileSize: normalizeU64Limit(
      security.maxFileSize,
      "security.maxFileSize",
    ),
    maxProcesses: normalizeU64Limit(
      security.maxProcesses,
      "security.maxProcesses",
    ),
    maxMemory: normalizeU64Limit(security.maxMemory, "security.maxMemory"),
    maxCpuTime: normalizeU64Limit(security.maxCpuTime, "security.maxCpuTime"),
    networkEnabled: security.networkEnabled,
    closeFds: security.closeFds,
  };
}

/**
 * Options for creating a SimpleBox.
 */
export interface SimpleBoxOptions {
  /** Container image to use (e.g., 'python:slim', 'alpine:latest') */
  image?: string;

  /** Path to local OCI layout directory (overrides image if provided) */
  rootfsPath?: string;

  /** Memory limit in MiB */
  memoryMib?: number;

  /** Number of CPU cores */
  cpus?: number;

  /** Disk size in GB for container rootfs (sparse, grows as needed) */
  diskSizeGb?: number;

  /** Optional runtime instance (uses global default if not provided) */
  runtime?: BoxRuntime;

  /** Optional name for the box (must be unique) */
  name?: string;

  /** Remove box when stopped (default: true) */
  autoRemove?: boolean;

  /** If true, reuse an existing box with the same name instead of failing (default: false) */
  reuseExisting?: boolean;

  /** Run box in detached mode (survives parent process exit, default: false) */
  detach?: boolean;

  /** Working directory inside container */
  workingDir?: string;

  /** Environment variables */
  env?: Record<string, string>;

  /** Volume mounts: a local hostPath, or a managedVolume by id or name. */
  volumes?: JsVolumeSpec[];

  /** Port mappings */
  ports?: Array<{
    hostPort?: number;
    guestPort: number;
    protocol?: string;
  }>;

  /** Structured network configuration. */
  network?: NetworkSpec;

  /** Secrets to inject into outbound HTTPS requests. */
  secrets?: (Secret | { secret: string })[];

  /**
   * Override image ENTRYPOINT directive.
   *
   * When set, completely replaces the image's ENTRYPOINT.
   * Use with `cmd` to build the full command:
   *   Final execution = entrypoint + cmd
   *
   * Example: For `docker:dind`, bypass the failing entrypoint script:
   *   `entrypoint: ["dockerd"]`, `cmd: ["--iptables=false"]`
   */
  entrypoint?: string[];

  /**
   * Override image CMD directive.
   *
   * The image ENTRYPOINT is preserved; these args replace the image's CMD.
   * Final execution = image_entrypoint + cmd.
   *
   * Example: For `docker:dind` (ENTRYPOINT=["dockerd-entrypoint.sh"]),
   * setting `cmd: ["--iptables=false"]` produces:
   * `["dockerd-entrypoint.sh", "--iptables=false"]`
   */
  cmd?: string[];

  /**
   * Override container user (UID/GID).
   *
   * Format: "uid", "uid:gid", or "username".
   * If not set, uses the image's USER directive (defaults to root "0:0").
   */
  user?: string;

  /** Expert-only container process options. */
  advanced?: AdvancedBoxOptions;

  /** Security isolation options for the box. */
  security?: SecurityOptions;
}

export interface ContainerCapabilities {
  /** Linux capabilities added to BoxLite's Docker-compatible baseline. */
  add?: string[];
  /** Linux capabilities removed from the resulting capability set. */
  drop?: string[];
}

export interface NetworkRateLimit {
  /** Guest to internet cap in kilobits per second. */
  txKbps?: number;
  /** Internet to guest cap in kilobits per second. */
  rxKbps?: number;
}

export interface AdvancedBoxOptions {
  /** Guest privilege; requires privileged_enabled from a REST server. */
  privileged?: boolean;
  capabilities?: ContainerCapabilities;
  /** VMM backend (`"libkrun"` or `"native"`). Omit for runtime default. */
  vmm?: BoxVmm;
  /**
   * Bandwidth caps in kilobits per second. 0 or omitted leaves a direction
   * unset: uncapped on a local runtime, the organization's limit on a hosted
   * server.
   */
  networkRateLimit?: NetworkRateLimit;
}

/** Box-scoped network operations for a SimpleBox. */
export class NetworkHandle {
  /** @internal */
  constructor(
    private readonly ensureBox: () => Promise<BoxLike>,
    private readonly existingBox: () => BoxLike,
  ) {}

  /** Replace inbound policy; a non-empty allowlist is unsupported. */
  async updateInbound(spec: InboundNetworkSpec): Promise<void> {
    validateNetworkReplacement(spec, "inbound");
    const box = this.existingBox();
    await box.network.updateInbound(spec);
  }

  /** Replace outbound policy. Include denials or pass denyNet: [] to clear them. */
  async updateOutbound(spec: OutboundNetworkSpec): Promise<void> {
    validateNetworkReplacement(spec, "outbound");
    const box = this.existingBox();
    await box.network.updateOutbound(spec);
  }

  /**
   * Prepare a one-shot tunnel to `target`, the service's TCP address as seen
   * from the box. For now its host must be localhost or the guest IP.
   */
  async tunnel(
    target: NativeSocketAddress,
    options?: TunnelOptions,
  ): Promise<BoxTunnel> {
    const box = await this.ensureBox();
    return new BoxTunnel(await box.network.tunnel(target, options));
  }

  /** Revoke the tunnel for a port; open connections are not closed. */
  async revokeTunnel(port: number): Promise<void> {
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      throw new RangeError("port must be an integer between 1 and 65535");
    }
    const box = await this.ensureBox();
    await box.network.revokeTunnel(port);
  }
}

function validateRules(field: "allowNet" | "denyNet", value: unknown): void {
  if (value === undefined) return;
  if (
    !Array.isArray(value) ||
    Array.from(value).some((rule) => typeof rule !== "string" || !rule.trim())
  ) {
    throw new TypeError(`${field} must be an array of non-empty rules`);
  }
}

function validatePolicyFields(
  spec: Record<string, unknown>,
  direction: "inbound" | "outbound",
): void {
  if (direction === "outbound") {
    validateRules("allowNet", spec.allowNet);
    validateRules("denyNet", spec.denyNet);
  }
  if (
    Object.keys(spec).some(
      (key) =>
        key !== "mode" &&
        key !== "allowNet" &&
        !(direction === "outbound" && key === "denyNet"),
    )
  ) {
    throw new TypeError(`unknown ${direction} policy field`);
  }
}

function validateNetworkReplacement(
  spec: unknown,
  direction: "inbound" | "outbound",
): void {
  if (
    !isRecord(spec) ||
    (spec.mode !== "enabled" && spec.mode !== "disabled")
  ) {
    throw new TypeError(`${direction}.mode must be "enabled" or "disabled"`);
  }
  validatePolicyFields(spec, direction);
  if (direction === "inbound") validateRules("allowNet", spec.allowNet ?? []);
  if (
    Array.isArray(spec.allowNet) &&
    spec.allowNet.length &&
    (direction === "inbound" || spec.mode === "disabled")
  ) {
    throw new TypeError(`${direction} ${spec.mode} does not support allowNet`);
  }
}

/**
 * Box-scoped live executions for a SimpleBox.
 *
 * The wrapper resolves the box only when an operation runs, so holding it never
 * creates or starts anything. An uncreated box lists nothing and cannot recover
 * or attach a session.
 */
export class Executions {
  /** @internal */
  constructor(private readonly existingBox: () => Promise<BoxLike | null>) {}

  /** List live executions without creating or starting a box. */
  async list(): Promise<ExecutionInfo[]> {
    const box = await this.existingBox();
    return box ? box.executions().list() : [];
  }

  /** Recover control without taking output from its current reader. */
  async get(executionId: string): Promise<JsExecution> {
    const box = await this.existingBox();
    if (!box) throw new Error("Box has not been created");
    return box.executions().get(executionId);
  }

  /** Attach to a discovered live session; never creates or starts a box. */
  async attach(executionId: string, stdin = true): Promise<JsExecution> {
    const box = await this.existingBox();
    if (!box) throw new Error("Box has not been created");
    return box.executions().attach(executionId, stdin);
  }
}

/**
 * Box-scoped guest SSH control for a SimpleBox.
 *
 * Only `configure` may start the box; `status`, `enable` and `disable` never start the
 * VM or its main command. Status results carry no credentials.
 */
export class SshHandle {
  /** @internal */
  constructor(private readonly ensureBox: () => Promise<BoxLike>) {}

  /** Validate and replace the SSH configuration, disconnecting clients. */
  async configure(config: SshConfig): Promise<SshStatus> {
    const box = await this.ensureBox();
    return box.ssh.configure(config);
  }

  /** Enable saved configuration on a running box; preserve healthy connections. */
  async enable(): Promise<SshStatus> {
    const box = await this.ensureBox();
    return box.ssh.enable();
  }

  /** Query SSH state without starting the VM or its main command. */
  async status(): Promise<SshStatus> {
    const box = await this.ensureBox();
    return box.ssh.status();
  }

  /** Stop SSH and disconnect clients; repeated calls are supported. */
  async disable(): Promise<SshStatus> {
    const box = await this.ensureBox();
    return box.ssh.disable();
  }
}

export class TunnelForwarder {
  constructor(private readonly forwarder: NativeTunnelForwarder) {}

  localAddr(): SocketAddress {
    return this.forwarder.localAddr();
  }

  wait(): Promise<void> {
    return this.forwarder.wait();
  }

  close(): Promise<void> {
    return this.forwarder.close();
  }
}

export class BoxTunnel {
  /** Wrap a prepared native tunnel handle. */
  constructor(private readonly tunnel: NativeBoxTunnel) {}

  /** Public URL of a remotely served tunnel, or null for a local one. */
  uri(): string | null {
    return this.tunnel.uri();
  }

  isPublic(): boolean {
    return this.tunnel.isPublic();
  }

  /** Full token on creation; masked on subsequent preparations. */
  token(): string | null {
    return this.tunnel.token();
  }

  /** Consume the tunnel and return its bidirectional byte stream. */
  async connect(): Promise<NativeBoxConnection> {
    return this.tunnel.connect();
  }

  async forward(listen: SocketAddress): Promise<TunnelForwarder> {
    return new TunnelForwarder(await this.tunnel.forward(listen));
  }
}

/**
 * Base class for specialized container types.
 *
 * This class provides the foundation for all specialized boxes:
 * - CodeBox: Python code execution sandbox
 * - BrowserBox: Browser automation
 * - ComputerBox: Desktop automation
 * - InteractiveBox: PTY terminal sessions
 *
 * ## Usage
 *
 * SimpleBox can be used directly for simple command execution:
 *
 * ```typescript
 * const box = new SimpleBox({ image: 'alpine:latest' });
 * try {
 *   const result = await box.exec('ls', '-la', '/');
 *   console.log(result.stdout);
 * } finally {
 *   await box.stop();
 * }
 * ```
 *
 * Or extended for specialized use cases:
 *
 * ```typescript
 * class MyBox extends SimpleBox {
 *   constructor() {
 *     super({ image: 'my-custom-image:latest' });
 *   }
 *
 *   async myMethod() {
 *     const result = await this.exec('my-command');
 *     return result.stdout;
 *   }
 * }
 * ```
 */
export class SimpleBox {
  /** Get the agent namespace without starting the Box. */
  get agents(): Agents {
    return {
      create: async (agent, options) =>
        (await this._ensureBox()).agents.create(agent, options),
      get: async (id) => (await this._ensureBox()).agents.get(id),
      list: async (agent, options) =>
        (await this._ensureBox()).agents.list(agent, options),
    };
  }

  /** Access the existing box's runtime mounts without starting it. */
  get mount(): MountHandle {
    if (!this._box) throw new Error("Box has not been created");
    return this._box.mount;
  }

  protected _runtime: BoxRuntime;
  protected _box: BoxLike | null = null;
  protected _boxPromise: Promise<BoxLike> | null = null;
  protected _name?: string;
  protected _boxOpts: JsBoxOptions;
  protected _reuseExisting: boolean;
  protected _created: boolean | null = null;
  readonly network: NetworkHandle;
  readonly ssh: SshHandle;
  private readonly _executions: Executions;

  /**
   * Create a new SimpleBox.
   *
   * The box is created lazily on first use (first exec() call).
   *
   * @param options - Box configuration options
   *
   * @example
   * ```typescript
   * const box = new SimpleBox({
   *   image: 'python:slim',
   *   memoryMib: 512,
   *   cpus: 2,
   *   name: 'my-box'
   * });
   * ```
   */
  constructor(options: SimpleBoxOptions = {}) {
    const JsBoxlite = getJsBoxlite();
    const security = normalizeSecurityOptions(options.security);
    const legacyOptions = options as SimpleBoxOptions & {
      allowNet?: unknown;
      network?: unknown;
    };

    if (legacyOptions.allowNet !== undefined) {
      throw new TypeError(
        "SimpleBoxOptions.allowNet was removed. Use network: { outbound: { mode, allowNet } }.",
      );
    }

    assertNetworkSpecShape(legacyOptions.network);

    // Use provided runtime or get global default
    if (options.runtime) {
      this._runtime = options.runtime;
    } else {
      this._runtime = JsBoxlite.withDefaultConfig();
    }

    // Convert options to BoxOptions format (stored for lazy creation)
    this._boxOpts = {
      image: options.image,
      rootfsPath: options.rootfsPath,
      cpus: options.cpus,
      memoryMib: options.memoryMib,
      diskSizeGb: options.diskSizeGb,
      autoRemove: options.autoRemove ?? true,
      detach: options.detach ?? false,
      workingDir: options.workingDir,
      env: options.env
        ? Object.entries(options.env).map(([key, value]) => ({ key, value }))
        : undefined,
      volumes: options.volumes,
      network: options.network,
      ports: options.ports,
      entrypoint: options.entrypoint,
      cmd: options.cmd,
      user: options.user,
      advanced: options.advanced
        ? {
            privileged: options.advanced.privileged,
            capabilities: options.advanced.capabilities
              ? {
                  add: [...(options.advanced.capabilities.add ?? [])],
                  drop: [...(options.advanced.capabilities.drop ?? [])],
                }
              : undefined,
            vmm: options.advanced.vmm,
            networkRateLimit: options.advanced.networkRateLimit,
          }
        : undefined,
      security,
      secrets: options.secrets,
    };

    this._name = options.name;
    this._reuseExisting = options.reuseExisting ?? false;
    this.network = new NetworkHandle(
      () => this._ensureBox(),
      () => {
        if (!this._box) {
          throw new Error(
            "Box not yet created. Call exec() before updating its policy.",
          );
        }
        return this._box;
      },
    );
    this.ssh = new SshHandle(() => this._ensureBox());
    this._executions = new Executions(async () => {
      if (this._box) return this._box;
      if (this._boxPromise) return await this._boxPromise;
      return null;
    });
  }

  /**
   * Get the live execution namespace without creating or starting the box.
   *
   * Usage: `await box.executions().list()`, `await box.executions().get(id)`.
   */
  executions(): Executions {
    return this._executions;
  }

  /**
   * Ensure the box is created (lazy initialization).
   * @internal
   */
  protected async _ensureBox(): Promise<BoxLike> {
    if (this._box) {
      return this._box;
    }

    // Avoid race condition with concurrent calls
    if (!this._boxPromise) {
      this._boxPromise = (async () => {
        if (this._reuseExisting) {
          const result = await this._runtime.getOrCreate(
            this._boxOpts,
            this._name,
          );
          this._created = result.created;
          return result.box;
        } else {
          this._created = true;
          return this._runtime.create(this._boxOpts, this._name);
        }
      })();
    }

    this._box = await this._boxPromise;
    return this._box;
  }

  /**
   * Get the box ID (ULID format).
   *
   * Note: Throws if called before the box is created (e.g., before first exec()).
   */
  get id(): string {
    if (!this._box) {
      throw new Error(
        "Box not yet created. Call exec() first or use getId() async method.",
      );
    }
    return this._box.id;
  }

  /**
   * Get the box ID asynchronously, creating the box if needed.
   */
  async getId(): Promise<string> {
    const box = await this._ensureBox();
    return box.id;
  }

  /**
   * Get the box name (if set).
   */
  get name(): string | undefined {
    return this._name;
  }

  /**
   * Whether this box was newly created (true) or an existing box was reused (false).
   *
   * Returns null if the box hasn't been created yet.
   */
  get created(): boolean | null {
    return this._created;
  }

  /**
   * Get box metadata.
   *
   * Note: The promise rejects if called before the box is created.
   */
  async info(): Promise<JsBoxInfo> {
    if (!this._box) {
      throw new Error("Box not yet created. Call exec() first.");
    }
    return this._box.info();
  }

  /**
   * Get box metadata asynchronously, creating the box if needed.
   */
  async getInfo(): Promise<JsBoxInfo> {
    const box = await this._ensureBox();
    return box.info();
  }

  /**
   * Resize CPU, memory, and/or root disk (or query current resources).
   */
  async resize(options?: JsResizeOptions): Promise<JsBoxResources> {
    const box = await this._ensureBox();
    return box.resize(options ?? null);
  }

  private _parseExecArgs<TOptions extends object>(
    argsOrFirstArg?: string | string[],
    envOrSecondArg?: Record<string, string> | string,
    optionsOrThirdArg?: TOptions | string,
    restArgs: string[] = [],
  ): {
    args: string[];
    envArray: Array<[string, string]> | undefined;
    options: TOptions | undefined;
  } {
    let args: string[];
    let env: Record<string, string> | undefined;
    let options: TOptions | undefined;

    if (Array.isArray(argsOrFirstArg)) {
      args = [...argsOrFirstArg];
      env = envOrSecondArg as Record<string, string> | undefined;
      if (optionsOrThirdArg && typeof optionsOrThirdArg === "object") {
        options = optionsOrThirdArg as TOptions;
      }
    } else {
      const allArgs: unknown[] = [
        argsOrFirstArg,
        envOrSecondArg,
        optionsOrThirdArg,
        ...restArgs,
      ].filter((a) => a !== undefined);

      const lastArg = allArgs[allArgs.length - 1];
      if (lastArg && typeof lastArg === "object" && !Array.isArray(lastArg)) {
        env = lastArg as Record<string, string>;
        args = allArgs
          .slice(0, -1)
          .filter((a): a is string => typeof a === "string");
      } else {
        env = undefined;
        args = allArgs.filter((a): a is string => typeof a === "string");
      }
    }

    const envArray = env
      ? Object.entries(env).map(([k, v]) => [k, v] as [string, string])
      : undefined;

    return { args, envArray, options };
  }

  /**
   * Execute a command in the box and collect the output.
   *
   * This is a convenience method that:
   * 1. Starts the command
   * 2. Collects all stdout and stderr
   * 3. Waits for completion
   * 4. Returns the result
   *
   * For streaming output, use the lower-level `this._box.exec()` directly.
   *
   * @param cmd - Command to execute (e.g., 'ls', 'python')
   * @param args - Arguments to the command
   * @param env - Environment variables (optional)
   *
   * @returns Promise resolving to ExecResult with exit code and output
   *
   * @example
   * ```typescript
   * // Simple execution
   * const result = await box.exec('ls', '-la', '/');
   * console.log(`Exit code: ${result.exitCode}`);
   * console.log(`Output:\n${result.stdout}`);
   *
   * // With environment variables
   * const result = await box.exec('env', [], { FOO: 'bar' });
   * console.log(result.stdout);
   * ```
   */
  async exec(cmd: string, ...args: string[]): Promise<ExecResult>;
  async exec(
    cmd: string,
    args: string[],
    env?: Record<string, string>,
    options?: ExecOptions,
  ): Promise<ExecResult>;
  async exec(
    cmd: string,
    argsOrFirstArg?: string | string[],
    envOrSecondArg?: Record<string, string> | string,
    optionsOrThirdArg?: ExecOptions | string,
    ...restArgs: string[]
  ): Promise<ExecResult> {
    const { args, envArray, options } = this._parseExecArgs<ExecOptions>(
      argsOrFirstArg,
      envOrSecondArg,
      optionsOrThirdArg,
      restArgs,
    );
    const user = options?.user;
    const timeoutSecs = options?.timeoutSecs;
    const cwd = options?.cwd;
    const sync = options?.sync ?? false;
    const maxOutputBytes = options?.maxOutputBytes;

    if (!sync && maxOutputBytes !== undefined) {
      throw new Error("maxOutputBytes requires sync: true");
    }

    // Ensure box is created, then execute via Rust
    const box = await this._ensureBox();
    if (sync) {
      const res = await box.exec(
        cmd,
        args,
        envArray,
        false,
        user,
        timeoutSecs,
        cwd,
        true,
        maxOutputBytes,
      );
      return {
        exitCode: res.exitCode,
        stdout: res.stdout,
        stderr: res.stderr,
        stdoutTruncated: res.stdoutTruncated,
        stderrTruncated: res.stderrTruncated,
        ...(res.errorMessage !== undefined
          ? { errorMessage: res.errorMessage }
          : {}),
      };
    }

    const execution = await box.exec(
      cmd,
      args,
      envArray,
      false,
      user,
      timeoutSecs,
      cwd,
    );

    // Collect stdout and stderr
    const stdoutLines: string[] = [];
    const stderrLines: string[] = [];

    // Get streams
    let stdout: JsExecStdout | null;
    let stderr: JsExecStderr | null;

    try {
      stdout = await execution.stdout();
    } catch (err) {
      // Stream not available (expected for some commands)
      stdout = null;
    }

    try {
      stderr = await execution.stderr();
    } catch (err) {
      // Stream not available (expected for some commands)
      stderr = null;
    }

    // Read stdout and stderr concurrently to avoid deadlock.
    // Sequential reads can deadlock when a process fills one pipe buffer
    // while the SDK is blocked reading the other.
    await Promise.all([
      (async () => {
        if (!stdout) return;
        try {
          while (true) {
            const line = await stdout.next();
            if (line === null) break;
            stdoutLines.push(line);
          }
        } catch {
          // Stream ended or error occurred
        }
      })(),
      (async () => {
        if (!stderr) return;
        try {
          while (true) {
            const line = await stderr.next();
            if (line === null) break;
            stderrLines.push(line);
          }
        } catch {
          // Stream ended or error occurred
        }
      })(),
    ]);

    // Wait for completion
    const result = await execution.wait();

    return {
      exitCode: result.exitCode,
      stdout: stdoutLines.join(""),
      stderr: stderrLines.join(""),
    };
  }

  /**
   * Copy a file or directory from the host into the container.
   *
   * **Note:** Destinations under a container mount (e.g. `/tmp`, `/dev/shm`,
   * volumes) are refused with an error naming the mount — files written there
   * would land behind it and be invisible to the container. Use a path outside
   * the mount, like `/root/`, or pipe a tar through `exec`.
   *
   * Files land owned by the box's exec user, so the workload can read them
   * without any chmod/chown of its own.
   *
   * @param hostPath - Absolute path on the host
   * @param containerDest - Absolute path inside the container
   * @param options - Copy options (recursive, overwrite, etc.)
   */
  async copyIn(
    hostPath: string,
    containerDest: string,
    options?: CopyOptions,
  ): Promise<void> {
    const box = await this._ensureBox();
    await box.copyIn(hostPath, containerDest, options);
  }

  /**
   * Copy a file or directory from the container to the host.
   *
   * **Note:** a source at or under a container mount (e.g. `/tmp`,
   * `/dev/shm`, volumes), or a directory containing one, is refused with an
   * error naming the mount — the archive would carry the files underneath it
   * rather than the ones the container sees. Copy a path outside the mount,
   * or pipe a tar through `exec`.
   *
   * @param containerSrc - Absolute path inside the container
   * @param hostDest - Absolute path on the host
   * @param options - Copy options (recursive, overwrite, etc.)
   */
  async copyOut(
    containerSrc: string,
    hostDest: string,
    options?: CopyOptions,
  ): Promise<void> {
    const box = await this._ensureBox();
    await box.copyOut(containerSrc, hostDest, options);
  }

  /**
   * Get box metrics (CPU, memory, disk, network stats, etc.).
   *
   * Never implicitly starts a box that has not been started yet.
   *
   * @returns Promise resolving to box metrics
   */
  async metrics() {
    if (!this._box) {
      throw new Error(
        "Box not started. Call exec() or start the box before querying metrics.",
      );
    }
    return this._box.metrics();
  }

  /** Prepare a one-shot tunnel to a TCP service inside this box. */
  async tunnel(
    target: NativeSocketAddress,
    options?: TunnelOptions,
  ): Promise<BoxTunnel> {
    return this.network.tunnel(target, options);
  }

  /**
   * Stop the box.
   *
   * Sends a graceful shutdown signal to the VM. If `autoRemove` is true
   * (default), the box files will be deleted after stopping.
   *
   * Does nothing if the box was never created.
   *
   * @example
   * ```typescript
   * await box.stop();
   * console.log('Box stopped');
   * ```
   */
  async stop(): Promise<void> {
    if (!this._box) {
      // Box was never created, nothing to stop
      return;
    }
    await this._box.stop();
  }

  /**
   * Implement async disposable pattern (TypeScript 5.2+).
   *
   * Allows using `await using` syntax for automatic cleanup:
   *
   * ```typescript
   * await using box = new SimpleBox({ image: 'alpine' });
   * // Box automatically stopped when leaving scope
   * ```
   */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.stop();
  }
}
