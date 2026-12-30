/** Agents, turns, configuration, and events. */
export type AgentJson =
  null | boolean | number | string | AgentJson[] | { [key: string]: AgentJson };
export interface AgentConfig {
  model?: string;
  reasoning?: string;
  instructions?: string;
  tools?: string[];
  mcp?: string[];
  permissions?: AgentJson;
  limits?: AgentJson;
  outputSchema?: AgentJson;
}
export interface AgentWaitOptions {
  timeoutSeconds?: number;
}
export interface AgentEventsOptions {
  after?: string;
}
export interface AgentControlOptions {
  idempotencyKey?: string;
}
export interface AgentCreateOptions extends AgentControlOptions {
  cwd?: string;
  config?: AgentConfig;
}
export interface AgentSendOptions extends AgentControlOptions {
  /** Defaults to queue. */
  mode?: "queue" | "reject";
  data?: AgentJson;
  /** Applies to this turn and later ones; omitted keeps the current model. */
  model?: string;
  /** One of the model's `reasoningLevels`; also applies to later turns. */
  reasoning?: string;
}
/** A model the agent can switch to. */
export interface AgentModel {
  id: string;
  name: string;
  /** Empty when the model has no choice of reasoning effort. */
  reasoningLevels: string[];
}
export type AgentStatus = "ready" | "busy" | "closing" | "closed" | "unknown";
export type AgentTurnStatus =
  | "queued"
  | "running"
  | "waiting_input"
  | "interrupting"
  | "completed"
  | "cancelled"
  | "failed"
  | "unknown";
export interface AgentRequest {
  id: string;
  turnId: string;
  kind:
    | { type: "question"; text: string; schema?: AgentJson }
    | { type: "permission"; tool: string; arguments: AgentJson };
}
export type AgentResponse =
  | { type: "answer"; text: string; data?: AgentJson }
  | { type: "permission"; approved: boolean };
export interface AgentSteeringReceipt {
  id: string;
  turnId: string;
  status: "accepted" | "applied" | "unused" | "unknown";
}
export interface AgentResult {
  turnId: string;
  status: AgentTurnStatus;
  outcome?: "answer" | "question";
  text?: string;
  data?: AgentJson;
  artifacts: string[];
  usage?: AgentJson;
  error?: string;
}
export interface AgentState {
  id: string;
  status: AgentStatus;
  cursor?: string;
  activeTurnId?: string;
  queuedTurnIds: string[];
  requests: AgentRequest[];
  steering: AgentSteeringReceipt[];
}
export interface AgentTurnState {
  id: string;
  agentId: string;
  status: AgentTurnStatus;
  cursor?: string;
  result?: AgentResult;
  requests: AgentRequest[];
  steering: AgentSteeringReceipt[];
}
/** Paging for `agent.items` and `agents.list`. */
export interface AgentPageOptions {
  /** 1 to 100; defaults to 50. */
  pageSize?: number;
  /** `nextPageToken` of the previous page. */
  pageToken?: string;
}
export interface AgentFileChange {
  kind: "add" | "delete" | "modify" | "move" | "copy";
  path: string;
  oldPath?: string;
  /** Absent when the patch was cut. */
  patch?: string;
}
export interface AgentToolCall {
  name: string;
  /** Agent Client Protocol tool kind. */
  kind:
    | "read"
    | "edit"
    | "delete"
    | "move"
    | "search"
    | "execute"
    | "think"
    | "fetch"
    | "switch_mode"
    | "other";
  title?: string;
  input?: AgentJson;
  output?: string;
  changes: AgentFileChange[];
}
export interface AgentPlanEntry {
  content: string;
  status: "pending" | "in_progress" | "completed";
}
/** One message, reasoning block, tool call, plan or compaction marker. */
export interface AgentItem {
  /** Stable across reads. */
  id: string;
  turnId?: string;
  parentId?: string;
  type:
    | "user_message"
    | "agent_message"
    | "reasoning"
    | "tool_call"
    | "plan"
    | "compaction";
  /** `completed` and `failed` are final. */
  status: "pending" | "in_progress" | "completed" | "failed";
  text?: string;
  tool?: AgentToolCall;
  plan?: AgentPlanEntry[];
  error?: { message: string };
  /** Some content was cut to keep the item within its bounds. */
  truncated: boolean;
}
/** Whether one turn waits, runs, or how it ended. */
export interface AgentTurnSummary {
  /** The `turnId` of its items. */
  id: string;
  /** `unknown` when the page cannot tell. */
  status: AgentTurnStatus;
  /** The message of a queued turn, which is not an item yet. */
  text?: string;
  /** Why a failed turn failed. */
  error?: string;
}
/** Items newest first. A page may be empty and still have a next page. */
export interface AgentItemPage {
  items: AgentItem[];
  /**
   * The turns of `items`, newest first, without one that an earlier page
   * listed. The newest page starts with the turns that still wait.
   */
  turns: AgentTurnSummary[];
  nextPageToken?: string;
}
export interface AgentSummary {
  id: string;
  agent: string;
  title?: string;
}
export interface AgentPage {
  agents: AgentSummary[];
  nextPageToken?: string;
}
export interface AgentCapabilities {
  operations: string[];
  inputKinds: string[];
  maxQueuedTurns?: number;
  maxPendingSteering?: number;
  idempotencyRetentionSeconds?: number;
}
export interface AgentEvent {
  cursor?: string;
  agentId: string;
  turnId?: string;
  kind: string;
  data: AgentJson;
}
export interface Agents {
  create(agent: string, options?: AgentCreateOptions): Promise<Agent>;
  get(agentId: string): Promise<Agent>;
  /** List the Box's conversations of one implementation, newest first. */
  list(agent: string, options?: AgentPageOptions): Promise<AgentPage>;
}
export interface Agent {
  close(options?: AgentControlOptions): Promise<void>;
  send(text: string, options?: AgentSendOptions): Promise<AgentTurn>;
  getTurn(turnId: string): Promise<AgentTurn>;
  /** Open the agent's events, after an opaque cursor where the adapter supports it. */
  events(options?: AgentEventsOptions): AgentEventStream;
  /** Read the state from the agent now; `state` is the handle's snapshot. */
  getState(): Promise<AgentState>;
  /** Read the models the agent can switch to, for `send`'s `model`. */
  models(): Promise<AgentModel[]>;
  /** Read one page of the conversation, newest item first. */
  items(options?: AgentPageOptions): Promise<AgentItemPage>;
  requests(): Promise<AgentRequest[]>;
  respond(
    requestId: string,
    response: AgentResponse,
    options?: AgentControlOptions,
  ): Promise<AgentTurn>;
  readonly state: AgentState;
  readonly config: AgentConfig;
  readonly capabilities: AgentCapabilities;
}
export interface AgentTurn {
  wait(options?: AgentWaitOptions): Promise<AgentResult>;
  events(options?: AgentEventsOptions): AgentEventStream;
  steer(
    text: string,
    options?: AgentControlOptions,
  ): Promise<AgentSteeringReceipt>;
  interrupt(options?: AgentControlOptions): Promise<void>;
  readonly state: AgentTurnState;
}

/** A live stream that retains an aborted read for the next caller. */
export interface AgentEventStream extends AsyncIterableIterator<AgentEvent> {
  opened(): Promise<void>;
  read(options?: { signal?: AbortSignal }): Promise<IteratorResult<AgentEvent>>;
  return(): Promise<IteratorResult<AgentEvent>>;
}

type RecordValue = Record<string, unknown>;
interface NativeStream {
  opened(): Promise<void>;
  nextEvent(): Promise<RecordValue | null>;
  close(): Promise<void>;
}
interface NativeTurn {
  wait(options?: AgentWaitOptions): Promise<RecordValue>;
  events(options?: AgentEventsOptions): NativeStream;
  steer(text: string, options?: AgentControlOptions): Promise<RecordValue>;
  interrupt(options?: AgentControlOptions): Promise<void>;
  readonly state: RecordValue;
}
interface NativeAgent {
  close(options?: AgentControlOptions): Promise<void>;
  send(text: string, options?: AgentSendOptions): Promise<NativeTurn>;
  getTurn(id: string): Promise<NativeTurn>;
  events(options?: AgentEventsOptions): NativeStream;
  getState(): Promise<RecordValue>;
  models(): Promise<RecordValue>;
  items(options?: AgentPageOptions): Promise<RecordValue>;
  requests(): Promise<RecordValue[]>;
  respond(
    id: string,
    response: AgentResponse,
    options?: AgentControlOptions,
  ): Promise<NativeTurn>;
  readonly state: RecordValue;
  readonly config: RecordValue;
  readonly capabilities: RecordValue;
}
export interface NativeAgents {
  create(agent: string, options?: RecordValue): Promise<NativeAgent>;
  get(id: string): Promise<NativeAgent>;
  list(agent: string, options?: AgentPageOptions): Promise<RecordValue>;
}

function fields(
  record: RecordValue,
  names: Record<string, string>,
  optional: string[] = [],
): RecordValue {
  const output: RecordValue = {};
  for (const [key, value] of Object.entries(record)) {
    if (value === null && optional.includes(key)) continue;
    output[names[key] ?? key] = value;
  }
  return output;
}
function request(record: RecordValue): AgentRequest {
  const result = fields(record, { turn_id: "turnId" });
  result.kind = fields(result.kind as RecordValue, {}, ["schema"]);
  return result as unknown as AgentRequest;
}
function receipt(record: RecordValue): AgentSteeringReceipt {
  return fields(record, {
    turn_id: "turnId",
  }) as unknown as AgentSteeringReceipt;
}
function result(record: RecordValue): AgentResult {
  return fields(record, { turn_id: "turnId" }, [
    "outcome",
    "text",
    "data",
    "usage",
    "error",
  ]) as unknown as AgentResult;
}
function turnState(record: RecordValue): AgentTurnState {
  const mapped = fields(record, { agent_id: "agentId" }, ["cursor", "result"]);
  if (mapped.result) mapped.result = result(mapped.result as RecordValue);
  mapped.requests = (mapped.requests as RecordValue[]).map(request);
  mapped.steering = (mapped.steering as RecordValue[]).map(receipt);
  return mapped as unknown as AgentTurnState;
}
function agentState(record: RecordValue): AgentState {
  const mapped = fields(
    record,
    { active_turn_id: "activeTurnId", queued_turn_ids: "queuedTurnIds" },
    ["cursor", "active_turn_id"],
  );
  mapped.requests = (mapped.requests as RecordValue[]).map(request);
  mapped.steering = (mapped.steering as RecordValue[]).map(receipt);
  return mapped as unknown as AgentState;
}
function item(record: RecordValue): AgentItem {
  const mapped = fields(record, { turn_id: "turnId", parent_id: "parentId" }, [
    "turn_id",
    "parent_id",
    "text",
    "tool",
    "plan",
    "error",
  ]);
  if (mapped.tool) {
    const tool = fields(mapped.tool as RecordValue, {}, [
      "title",
      "input",
      "output",
    ]);
    tool.changes = (tool.changes as RecordValue[]).map((change) =>
      fields(change, { old_path: "oldPath" }, ["old_path", "patch"]),
    );
    mapped.tool = tool;
  }
  return mapped as unknown as AgentItem;
}
function itemPage(record: RecordValue): AgentItemPage {
  const mapped = fields(record, { next_page_token: "nextPageToken" }, [
    "next_page_token",
  ]);
  mapped.items = (mapped.items as RecordValue[]).map(item);
  mapped.turns = (mapped.turns as RecordValue[]).map((turn) =>
    fields(turn, {}, ["text", "error"]),
  );
  return mapped as unknown as AgentItemPage;
}
function agentPage(record: RecordValue): AgentPage {
  const mapped = fields(record, { next_page_token: "nextPageToken" }, [
    "next_page_token",
  ]);
  mapped.agents = (mapped.agents as RecordValue[]).map((agent) =>
    fields(agent, {}, ["title"]),
  );
  return mapped as unknown as AgentPage;
}
function event(record: RecordValue): AgentEvent {
  return fields(record, { agent_id: "agentId", turn_id: "turnId" }, [
    "cursor",
    "turn_id",
  ]) as unknown as AgentEvent;
}
function abortError(): Error {
  const error = new Error("The operation was aborted");
  error.name = "AbortError";
  return error;
}
async function abortable<T>(
  promise: Promise<T>,
  signal?: AbortSignal,
  canAbort: () => boolean = () => true,
): Promise<T> {
  if (!signal) return promise;
  if (signal.aborted) throw abortError();
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => {
      if (canAbort()) reject(abortError());
    };
    signal.addEventListener("abort", onAbort, { once: true });
    promise
      .then(resolve, reject)
      .finally(() => signal.removeEventListener("abort", onAbort));
  });
}
class EventStream implements AgentEventStream {
  private pending?: Promise<RecordValue | null>;
  private tail: Promise<void> = Promise.resolve();
  private closed = false;
  private closing?: Promise<void>;
  constructor(private readonly native: NativeStream) {}
  opened(): Promise<void> {
    return this.native.opened();
  }
  [Symbol.asyncIterator](): AgentEventStream {
    return this;
  }
  next(): Promise<IteratorResult<AgentEvent>> {
    return this.read();
  }
  read(options?: {
    signal?: AbortSignal;
  }): Promise<IteratorResult<AgentEvent>> {
    const signal = options?.signal;
    let delivered = false;
    const operation = this.tail.then(
      async (): Promise<IteratorResult<AgentEvent>> => {
        if (signal?.aborted) throw abortError();
        if (this.closed) return { done: true, value: undefined };
        try {
          await abortable(this.opened(), signal);
          if (this.closed) return { done: true, value: undefined };
          this.pending ??= this.native.nextEvent();
          const item = await abortable(this.pending, signal);
          if (signal?.aborted) throw abortError();
          this.pending = undefined;
          if (item === null) {
            this.closed = true;
            delivered = true;
            return { done: true, value: undefined };
          }
          const result = { done: false as const, value: event(item) };
          delivered = true;
          return result;
        } catch (error) {
          if (!signal?.aborted) {
            this.pending = undefined;
            this.closed = true;
            await this.native.close();
          }
          throw error;
        }
      },
    );
    this.tail = operation.then(
      () => undefined,
      () => undefined,
    );
    return abortable(operation, signal, () => !delivered);
  }
  async return(): Promise<IteratorResult<AgentEvent>> {
    this.closed = true;
    this.closing ??= this.native.close();
    await this.closing;
    return { done: true, value: undefined };
  }
}
class WrappedTurn implements AgentTurn {
  constructor(private readonly native: NativeTurn) {}
  async wait(options?: AgentWaitOptions): Promise<AgentResult> {
    return result(await this.native.wait(options));
  }
  events(options?: AgentEventsOptions): AgentEventStream {
    return new EventStream(this.native.events(options));
  }
  async steer(
    text: string,
    options?: AgentControlOptions,
  ): Promise<AgentSteeringReceipt> {
    return receipt(await this.native.steer(text, options));
  }
  interrupt(options?: AgentControlOptions): Promise<void> {
    return this.native.interrupt(options);
  }
  get state(): AgentTurnState {
    return turnState(this.native.state);
  }
}
class WrappedAgent implements Agent {
  constructor(private readonly native: NativeAgent) {}
  close(options?: AgentControlOptions): Promise<void> {
    return this.native.close(options);
  }
  async send(text: string, options?: AgentSendOptions): Promise<AgentTurn> {
    return new WrappedTurn(await this.native.send(text, options));
  }
  async getTurn(id: string): Promise<AgentTurn> {
    return new WrappedTurn(await this.native.getTurn(id));
  }
  events(options?: AgentEventsOptions): AgentEventStream {
    return new EventStream(this.native.events(options));
  }
  async getState(): Promise<AgentState> {
    return agentState(await this.native.getState());
  }
  async models(): Promise<AgentModel[]> {
    const { models } = await this.native.models();
    return (models as RecordValue[]).map(
      ({ reasoning_levels, ...model }) =>
        ({ ...model, reasoningLevels: reasoning_levels }) as AgentModel,
    );
  }
  async items(options?: AgentPageOptions): Promise<AgentItemPage> {
    return itemPage(await this.native.items(options));
  }
  async requests(): Promise<AgentRequest[]> {
    return (await this.native.requests()).map(request);
  }
  async respond(
    id: string,
    response: AgentResponse,
    options?: AgentControlOptions,
  ): Promise<AgentTurn> {
    return new WrappedTurn(await this.native.respond(id, response, options));
  }
  get state(): AgentState {
    return agentState(this.native.state);
  }
  get config(): AgentConfig {
    return fields(this.native.config, {
      output_schema: "outputSchema",
    }) as AgentConfig;
  }
  get capabilities(): AgentCapabilities {
    return fields(
      this.native.capabilities,
      {
        input_kinds: "inputKinds",
        max_queued_turns: "maxQueuedTurns",
        max_pending_steering: "maxPendingSteering",
        idempotency_retention_seconds: "idempotencyRetentionSeconds",
      },
      [
        "max_queued_turns",
        "max_pending_steering",
        "idempotency_retention_seconds",
      ],
    ) as unknown as AgentCapabilities;
  }
}
export function wrapAgents(native: NativeAgents): Agents {
  const create = native.create.bind(native);
  const get = native.get.bind(native);
  const { list } = native;
  Object.defineProperties(native, {
    create: {
      configurable: true,
      value: async (agent: string, options?: AgentCreateOptions) => {
        const input = options ? ({ ...options } as RecordValue) : undefined;
        if (input && options?.config)
          input.config = fields(options.config as RecordValue, {
            outputSchema: "output_schema",
          });
        return new WrappedAgent(await create(agent, input));
      },
    },
    get: {
      configurable: true,
      value: async (id: string) => new WrappedAgent(await get(id)),
    },
    list: {
      configurable: true,
      value: async (agent: string, options?: AgentPageOptions) =>
        agentPage(await list.call(native, agent, options)),
    },
  });
  return native as unknown as Agents;
}
