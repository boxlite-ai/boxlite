import { describe, expect, test, vi } from "vitest";
import { wrapAgents, type NativeAgents } from "../lib/agents.js";

function setup() {
  let deliver!: (event: Record<string, unknown> | null) => void;
  const pending = new Promise<Record<string, unknown> | null>((resolve) => {
    deliver = resolve;
  });
  let markStarted!: () => void;
  const started = new Promise<void>((resolve) => {
    markStarted = resolve;
  });
  const stream = {
    opened: vi.fn().mockResolvedValue(undefined),
    nextEvent: vi.fn(() => {
      markStarted();
      return pending;
    }),
    close: vi.fn(async () => {
      deliver(null);
    }),
  };
  const native = {
    create: vi.fn(),
    get: async () => ({ events: () => stream }),
  } as unknown as NativeAgents;
  return { native, stream, deliver, started };
}

describe("agent event stream", () => {
  test("abort near delivery never discards an event", async () => {
    for (let delay = 0; delay < 16; delay++) {
      let deliver!: (event: Record<string, unknown>) => void;
      const stream = {
        opened: vi.fn().mockResolvedValue(undefined),
        nextEvent: vi
          .fn()
          .mockImplementationOnce(
            () =>
              new Promise((resolve) => {
                deliver = resolve;
              }),
          )
          .mockResolvedValue({ agent_id: "a", kind: "second", data: null }),
        close: vi.fn().mockResolvedValue(undefined),
      };
      const native = {
        create: vi.fn(),
        get: async () => ({ events: () => stream }),
      } as unknown as NativeAgents;
      const events = (await wrapAgents(native).get("agent")).events();
      const controller = new AbortController();
      const first = events.read({ signal: controller.signal }).then(
        (value) => ({ value }),
        (error: unknown) => ({ error }),
      );
      await vi.waitFor(() => expect(stream.nextEvent).toHaveBeenCalledOnce());
      deliver({ agent_id: "a", kind: "first", data: null });
      for (let i = 0; i < delay; i++) await Promise.resolve();
      controller.abort();
      const outcome = await first;
      if ("error" in outcome) {
        expect(outcome.error).toMatchObject({ name: "AbortError" });
        expect((await events.next()).value?.kind).toBe("first");
      } else {
        expect(outcome.value.value?.kind).toBe("first");
        expect((await events.next()).value?.kind).toBe("second");
      }
      await events.return();
    }

    const { native, deliver, started } = setup();
    const events = (await wrapAgents(native).get("agent")).events();
    const first = events.next();
    await started;
    const controller = new AbortController();
    const queued = events.read({ signal: controller.signal });
    controller.abort();
    await expect(queued).rejects.toMatchObject({ name: "AbortError" });
    deliver({ agent_id: "a", kind: "first", data: null });
    await expect(first).resolves.toMatchObject({ value: { kind: "first" } });
    await events.return();
  });
  test("open failure reaches opened and the first read once", async () => {
    const stream = {
      opened: vi.fn().mockRejectedValue(new Error("open failed")),
      nextEvent: vi.fn(),
      close: vi.fn().mockResolvedValue(undefined),
    };
    const native = {
      create: vi.fn(),
      get: async () => ({ events: () => stream }),
    } as unknown as NativeAgents;
    const events = (await wrapAgents(native).get("agent")).events();
    await expect(events.opened()).rejects.toThrow("open failed");
    await expect(events.next()).rejects.toThrow("open failed");
    await expect(events.next()).resolves.toMatchObject({ done: true });
    expect(stream.nextEvent).not.toHaveBeenCalled();
  });

  test("read errors follow earlier events once", async () => {
    const stream = {
      opened: vi.fn().mockResolvedValue(undefined),
      nextEvent: vi
        .fn()
        .mockResolvedValueOnce({ agent_id: "a", kind: "first", data: null })
        .mockRejectedValueOnce(new Error("read failed")),
      close: vi.fn().mockResolvedValue(undefined),
    };
    const native = {
      create: vi.fn(),
      get: async () => ({ events: () => stream }),
    } as unknown as NativeAgents;
    const events = (await wrapAgents(native).get("agent")).events();
    await expect(events.next()).resolves.toMatchObject({
      value: { kind: "first" },
    });
    await expect(events.next()).rejects.toThrow("read failed");
    await expect(events.next()).resolves.toMatchObject({ done: true });
    expect(stream.close).toHaveBeenCalledOnce();
  });

  test("natural end stops iteration", async () => {
    const stream = {
      opened: vi.fn().mockResolvedValue(undefined),
      nextEvent: vi.fn().mockResolvedValue(null),
      close: vi.fn().mockResolvedValue(undefined),
    };
    const native = {
      create: vi.fn(),
      get: async () => ({ events: () => stream }),
    } as unknown as NativeAgents;
    const events = (await wrapAgents(native).get("agent")).events();
    await expect(events.next()).resolves.toMatchObject({ done: true });
    await expect(events.next()).resolves.toMatchObject({ done: true });
    expect(stream.nextEvent).toHaveBeenCalledOnce();
  });
  test("an aborted read preserves the event for the next caller", async () => {
    const { native, stream, deliver, started } = setup();
    const agent = await wrapAgents(native).get("agent");
    const events = agent.events();
    await events.opened();
    const controller = new AbortController();
    const first = events.read({ signal: controller.signal });
    await started;
    controller.abort();
    await expect(first).rejects.toMatchObject({ name: "AbortError" });
    deliver({
      agent_id: "a",
      turn_id: "t",
      cursor: null,
      kind: "message",
      data: { turn_id: 1 },
    });
    await expect(events.next()).resolves.toEqual({
      done: false,
      value: {
        agentId: "a",
        turnId: "t",
        kind: "message",
        data: { turn_id: 1 },
      },
    });
    expect(stream.nextEvent).toHaveBeenCalledOnce();
    await events.return();
  });

  test("closing resolves a pending read and closes once", async () => {
    const { native, stream, started } = setup();
    const agent = await wrapAgents(native).get("agent");
    const events = agent.events();
    const reading = events.next();
    await started;
    await Promise.all([events.return(), events.return()]);
    await expect(reading).resolves.toEqual({ done: true, value: undefined });
    expect(stream.close).toHaveBeenCalledOnce();
  });

  test("concurrent reads receive events in call order", async () => {
    let first!: (event: Record<string, unknown>) => void;
    let second!: (event: Record<string, unknown>) => void;
    const stream = {
      opened: vi.fn().mockResolvedValue(undefined),
      nextEvent: vi
        .fn()
        .mockImplementationOnce(
          () =>
            new Promise((resolve) => {
              first = resolve;
            }),
        )
        .mockImplementationOnce(
          () =>
            new Promise((resolve) => {
              second = resolve;
            }),
        ),
      close: vi.fn().mockResolvedValue(undefined),
    };
    const native = {
      create: vi.fn(),
      get: async () => ({ events: () => stream }),
    } as unknown as NativeAgents;
    const events = (await wrapAgents(native).get("agent")).events();
    const one = events.next();
    const two = events.next();
    await vi.waitFor(() => expect(stream.nextEvent).toHaveBeenCalledTimes(1));
    first({ agent_id: "a", kind: "first", data: null });
    await expect(one).resolves.toMatchObject({ value: { kind: "first" } });
    await vi.waitFor(() => expect(stream.nextEvent).toHaveBeenCalledTimes(2));
    second({ agent_id: "a", kind: "second", data: null });
    await expect(two).resolves.toMatchObject({ value: { kind: "second" } });
    await events.return();
  });
});

test("maps nested turn records without renaming free JSON", async () => {
  const data = { turn_id: "inside", value: null };
  const native = {
    create: vi.fn(),
    get: async () => ({
      getTurn: async () => ({
        state: {
          id: "turn",
          agent_id: "agent",
          status: "completed",
          cursor: null,
          result: {
            turn_id: "turn",
            status: "completed",
            outcome: null,
            text: null,
            data,
            artifacts: [],
            usage: null,
            error: null,
          },
          requests: [
            {
              id: "request",
              turn_id: "turn",
              kind: { type: "question", text: "continue?", schema: data },
            },
          ],
          steering: [{ id: "steer", turn_id: "turn", status: "accepted" }],
        },
      }),
    }),
  } as unknown as NativeAgents;
  const turn = await (await wrapAgents(native).get("agent")).getTurn("turn");
  expect(turn.state).toEqual({
    id: "turn",
    agentId: "agent",
    status: "completed",
    result: { turnId: "turn", status: "completed", data, artifacts: [] },
    requests: [
      {
        id: "request",
        turnId: "turn",
        kind: { type: "question", text: "continue?", schema: data },
      },
    ],
    steering: [{ id: "steer", turnId: "turn", status: "accepted" }],
  });
});

test("maps items, state and list to camel case and keeps free JSON", async () => {
  const items = vi.fn(async () => ({
    items: [
      {
        id: "c",
        turn_id: "t",
        parent_id: null,
        type: "tool_call",
        status: "failed",
        text: null,
        tool: {
          name: "edit",
          kind: "edit",
          title: null,
          input: { old_path: null },
          output: null,
          changes: [{ kind: "move", path: "b", old_path: "a", patch: null }],
        },
        plan: null,
        error: { message: "m" },
        truncated: true,
      },
    ],
    turns: [
      { id: "q", status: "queued", text: "next", error: null },
      { id: "t", status: "failed", text: null, error: "quota" },
    ],
    next_page_token: "n",
  }));
  const list = vi.fn(async () => ({
    agents: [{ id: "a", agent: "codex", title: null }],
    next_page_token: null,
  }));
  const native = {
    create: vi.fn(),
    get: async () => ({
      items,
      getState: async () => ({
        id: "a",
        status: "busy",
        cursor: null,
        active_turn_id: "t",
        queued_turn_ids: [],
        requests: [],
        steering: [],
      }),
    }),
    list,
  } as unknown as NativeAgents;
  const agents = wrapAgents(native);
  const agent = await agents.get("a");
  expect(await agent.items({ pageSize: 2 })).toStrictEqual({
    items: [
      {
        id: "c",
        turnId: "t",
        type: "tool_call",
        status: "failed",
        tool: {
          name: "edit",
          kind: "edit",
          input: { old_path: null },
          changes: [{ kind: "move", path: "b", oldPath: "a" }],
        },
        error: { message: "m" },
        truncated: true,
      },
    ],
    turns: [
      { id: "q", status: "queued", text: "next" },
      { id: "t", status: "failed", error: "quota" },
    ],
    nextPageToken: "n",
  });
  expect(items).toHaveBeenCalledWith({ pageSize: 2 });
  expect((await agent.getState()).activeTurnId).toBe("t");
  expect(await agents.list("codex", { pageToken: "p" })).toStrictEqual({
    agents: [{ id: "a", agent: "codex" }],
  });
  expect(list).toHaveBeenCalledWith("codex", { pageToken: "p" });
});

test("forwards requests and responses without changing free JSON", async () => {
  const data = { turn_id: "inside", value: null };
  const respond = vi.fn().mockResolvedValue({});
  const native = {
    create: vi.fn(),
    get: async () => ({
      requests: async () => [
        {
          id: "r",
          turn_id: "t",
          kind: { type: "question", text: "?", schema: data },
        },
      ],
      respond,
    }),
  } as unknown as NativeAgents;
  const agent = await wrapAgents(native).get("agent");
  expect(await agent.requests()).toEqual([
    {
      id: "r",
      turnId: "t",
      kind: { type: "question", text: "?", schema: data },
    },
  ]);
  const response = { type: "answer" as const, text: "yes", data };
  await agent.respond("r", response, { idempotencyKey: "key" });
  expect(respond).toHaveBeenCalledWith("r", response, {
    idempotencyKey: "key",
  });
});

test("agent calls forward options and map core records", async () => {
  const freeData = { turn_id: "inside", empty: null };
  const result = {
    turn_id: "t",
    status: "completed",
    outcome: "answer",
    text: "done",
    data: freeData,
    artifacts: [],
    usage: null,
    error: null,
  };
  const control = { idempotencyKey: "key" };
  const turn = {
    wait: vi.fn().mockResolvedValue(result),
    steer: vi
      .fn()
      .mockResolvedValue({ id: "s", turn_id: "t", status: "accepted" }),
    interrupt: vi.fn().mockResolvedValue(undefined),
    events: vi
      .fn()
      .mockReturnValue({ opened: vi.fn(), nextEvent: vi.fn(), close: vi.fn() }),
  };
  const agent = {
    state: {
      id: "a",
      status: "ready",
      cursor: null,
      active_turn_id: null,
      queued_turn_ids: [],
      requests: [],
      steering: [],
    },
    config: { model: "m", output_schema: freeData },
    capabilities: {
      operations: ["agent.send"],
      input_kinds: ["text"],
      max_queued_turns: null,
      max_pending_steering: null,
      idempotency_retention_seconds: null,
    },
    send: vi.fn().mockResolvedValue(turn),
    getTurn: vi.fn().mockResolvedValue(turn),
    close: vi.fn().mockResolvedValue(undefined),
  };
  const create = vi.fn().mockResolvedValue(agent);
  const native = {
    create,
    get: vi.fn().mockResolvedValue(agent),
  } as unknown as NativeAgents;
  const agents = wrapAgents(native);
  const wrapped = await agents.create("opencode", {
    config: { outputSchema: freeData },
  });
  expect(create).toHaveBeenCalledWith("opencode", {
    config: { output_schema: freeData },
  });
  expect(wrapped.state).toEqual({
    id: "a",
    status: "ready",
    queuedTurnIds: [],
    requests: [],
    steering: [],
  });
  expect(wrapped.config).toEqual({ model: "m", outputSchema: freeData });
  expect(wrapped.capabilities).toEqual({
    operations: ["agent.send"],
    inputKinds: ["text"],
  });
  const sent = await wrapped.send("hello", { mode: "reject", data: freeData });
  expect(agent.send).toHaveBeenCalledWith("hello", {
    mode: "reject",
    data: freeData,
  });
  expect(await sent.wait({ timeoutSeconds: 2 })).toEqual({
    turnId: "t",
    status: "completed",
    outcome: "answer",
    text: "done",
    data: freeData,
    artifacts: [],
  });
  expect(turn.wait).toHaveBeenCalledWith({ timeoutSeconds: 2 });
  expect(await sent.steer("continue", control)).toEqual({
    id: "s",
    turnId: "t",
    status: "accepted",
  });
  expect(turn.steer).toHaveBeenCalledWith("continue", control);
  await sent.interrupt(control);
  expect(turn.interrupt).toHaveBeenCalledWith(control);
  sent.events({ after: "cursor" });
  expect(turn.events).toHaveBeenCalledWith({ after: "cursor" });
  await wrapped.close(control);
  expect(agent.close).toHaveBeenCalledWith(control);
});
