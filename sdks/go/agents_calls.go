package boxlite

/*
#include "agents_bridge.h"
*/
import "C"

import (
	"context"
	"encoding/json"
	"runtime"
	"unicode/utf8"
)

func agentContextError(ctx context.Context) error {
	if ctx == nil {
		return agentJSONError(ErrInvalidArgument, "nil context")
	}
	return ctx.Err()
}
func agentFromResult(h *agentSession, err error) (*Agent, error) {
	if err != nil {
		return nil, err
	}
	return wrapAgent(h)
}
func turnFromResult(h *agentTurnHandle, err error) (*AgentTurn, error) {
	if err != nil {
		return nil, err
	}
	return wrapAgentTurn(h), nil
}
func agentJSONCall[T any, P comparable](ctx context.Context, h *agentHandle[P], submit func(P, C.uintptr_t, *C.CBoxliteError) C.enum_BoxliteErrorCode, parse func([]byte) (T, error)) (T, error) {
	data, err := agentCall[[]byte](ctx, h, submit, nil)
	if err != nil {
		var zero T
		return zero, err
	}
	return parse(data)
}

func (a *Agents) Create(ctx context.Context, agent string, options AgentCreateOptions) (*Agent, error) {
	return a.createWithPresence(ctx, agent, agentCreateOptionsWithPresence{
		Cwd: nonemptyAgentString(options.Cwd), Config: options.Config.withPresence(), IdempotencyKey: options.IdempotencyKey,
	})
}

// createWithPresence preserves explicitly supplied empty options during creation.
func (a *Agents) createWithPresence(ctx context.Context, agent string, options agentCreateOptionsWithPresence) (*Agent, error) {
	defer runtime.KeepAlive(a)
	if err := agentContextError(ctx); err != nil {
		return nil, err
	}
	config, err := options.Config.encode()
	if err != nil {
		return nil, err
	}
	var args agentArguments
	defer args.free()
	name := args.string(agent, "agent", false)
	opts := C.struct_CAgentCreateOptions{cwd: args.optionalString(options.Cwd, "cwd"), config_json: args.string(string(config), "config", false), idempotency_key: args.string(options.IdempotencyKey, "idempotency_key", true)}
	if args.err != nil {
		return nil, args.err
	}
	h, err := a.namespace()
	if err != nil {
		return nil, err
	}
	return agentFromResult(agentCall[*agentSession](ctx, h, func(p *C.struct_CAgents, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_create(p, name, &opts, token, e)
	}, func(h *agentSession) { h.release() }))
}

func (a *Agents) Get(ctx context.Context, agentID string) (*Agent, error) {
	defer runtime.KeepAlive(a)
	if err := agentContextError(ctx); err != nil {
		return nil, err
	}
	var args agentArguments
	defer args.free()
	id := args.string(agentID, "agent_id", false)
	if args.err != nil {
		return nil, args.err
	}
	h, err := a.namespace()
	if err != nil {
		return nil, err
	}
	return agentFromResult(agentCall[*agentSession](ctx, h, func(p *C.struct_CAgents, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_get(p, id, token, e)
	}, func(h *agentSession) { h.release() }))
}

// List returns the Box's conversations of one implementation, newest first.
// Subagent conversations are left out.
func (a *Agents) List(ctx context.Context, agent string, options AgentPageOptions) (*AgentPage, error) {
	defer runtime.KeepAlive(a)
	if err := agentContextError(ctx); err != nil {
		return nil, err
	}
	var args agentArguments
	defer args.free()
	name := args.string(agent, "agent", false)
	opts := args.page(options)
	if args.err != nil {
		return nil, args.err
	}
	h, err := a.namespace()
	if err != nil {
		return nil, err
	}
	return agentJSONCall(ctx, h, func(p *C.struct_CAgents, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agents_list(p, name, &opts, token, e)
	}, parseAgentPage)
}

func (s *Agent) getStateWithPresence(ctx context.Context) (*agentStateWithPresence, error) {
	defer runtime.KeepAlive(s)
	return agentJSONCall(ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_get_state(p, token, e)
	}, parseAgentStateWithPresence)
}

// GetState reads the agent's state from its native service now. State returns
// the snapshot the handle holds instead.
func (s *Agent) GetState(ctx context.Context) (*AgentState, error) {
	state, err := s.getStateWithPresence(ctx)
	return state.legacy(), err
}

// Models reads the models the agent can switch to, for AgentSendOptions.Model.
func (s *Agent) Models(ctx context.Context) ([]AgentModel, error) {
	defer runtime.KeepAlive(s)
	return agentJSONCall(ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_models(p, token, e)
	}, parseAgentModels)
}

// Items reads one page of the conversation, newest item first.
func (s *Agent) Items(ctx context.Context, options AgentPageOptions) (*AgentItemPage, error) {
	defer runtime.KeepAlive(s)
	var args agentArguments
	defer args.free()
	opts := args.page(options)
	if args.err != nil {
		return nil, args.err
	}
	return agentJSONCall(ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_items(p, &opts, token, e)
	}, parseAgentItemPage)
}

func (s *Agent) Close(ctx context.Context, options AgentControlOptions) error {
	defer runtime.KeepAlive(s)
	var args agentArguments
	defer args.free()
	opts := args.control(options)
	if args.err != nil {
		return args.err
	}
	_, err := agentCall[[]byte](ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_close(p, &opts, token, e)
	}, nil)
	return err
}

func (s *Agent) Send(ctx context.Context, text string, options AgentSendOptions) (*AgentTurn, error) {
	defer runtime.KeepAlive(s)
	var mode C.int32_t
	switch options.Mode {
	case "", AgentSendQueue:
	case AgentSendReject:
		mode = 1
	default:
		return nil, agentJSONError(ErrInvalidArgument, "invalid send mode")
	}
	if len(options.Data) > 0 && (!utf8.Valid(options.Data) || !json.Valid(options.Data)) {
		return nil, agentJSONError(ErrInvalidArgument, "invalid send data JSON")
	}
	var args agentArguments
	defer args.free()
	input := args.string(text, "text", false)
	opts := C.struct_CAgentSendOptions{mode: mode, data_json: args.string(string(agentRaw(options.Data)), "data", true), idempotency_key: args.string(options.IdempotencyKey, "idempotency_key", true), model: args.string(options.Model, "model", true), reasoning: args.string(options.Reasoning, "reasoning", true)}
	if args.err != nil {
		return nil, args.err
	}
	return turnFromResult(agentCall[*agentTurnHandle](ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_send(p, input, &opts, token, e)
	}, func(h *agentTurnHandle) { h.release() }))
}

func (s *Agent) GetTurn(ctx context.Context, turnID string) (*AgentTurn, error) {
	defer runtime.KeepAlive(s)
	var args agentArguments
	defer args.free()
	id := args.string(turnID, "turn_id", false)
	if args.err != nil {
		return nil, args.err
	}
	return turnFromResult(agentCall[*agentTurnHandle](ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_get_turn(p, id, token, e)
	}, func(h *agentTurnHandle) { h.release() }))
}

func (s *Agent) Requests(ctx context.Context) ([]AgentRequest, error) {
	defer runtime.KeepAlive(s)
	return agentJSONCall(ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_requests(p, token, e)
	}, parseAgentRequests)
}

func (s *Agent) Respond(ctx context.Context, requestID string, response AgentResponse, options AgentControlOptions) (*AgentTurn, error) {
	defer runtime.KeepAlive(s)
	encoded, err := agentResponseJSON(response)
	if err != nil {
		return nil, err
	}
	var args agentArguments
	defer args.free()
	id := args.string(requestID, "request_id", false)
	input := args.string(string(encoded), "response", false)
	opts := args.control(options)
	if args.err != nil {
		return nil, args.err
	}
	return turnFromResult(agentCall[*agentTurnHandle](ctx, agentSessionOf(s), func(p *C.struct_CAgent, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_respond(p, id, input, &opts, token, e)
	}, func(h *agentTurnHandle) { h.release() }))
}

func (s *Agent) State() (*AgentState, error) {
	value, err := s.stateWithPresence()
	return value.legacy(), err
}

// stateWithPresence retrieves one native snapshot with nullable fields intact.
func (s *Agent) stateWithPresence() (*agentStateWithPresence, error) {
	defer runtime.KeepAlive(s)
	return agentGetter(agentSessionOf(s), func(p *C.struct_CAgent, j **C.char, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_agent_state(p, j, e)
	}, parseAgentStateWithPresence)
}
func (s *Agent) Config() (*AgentConfig, error) {
	value, err := s.configWithPresence()
	return value.legacy(), err
}

// configWithPresence retrieves one native snapshot with nullable fields intact.
func (s *Agent) configWithPresence() (*agentConfigWithPresence, error) {
	defer runtime.KeepAlive(s)
	return agentGetter(agentSessionOf(s), func(p *C.struct_CAgent, j **C.char, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_agent_config(p, j, e)
	}, parseAgentConfigWithPresence)
}
func (s *Agent) Capabilities() (*AgentCapabilities, error) {
	defer runtime.KeepAlive(s)
	return agentGetter(agentSessionOf(s), func(p *C.struct_CAgent, j **C.char, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_agent_capabilities(p, j, e)
	}, parseAgentCapabilities)
}
func (t *AgentTurn) State() (*AgentTurnState, error) {
	value, err := t.stateWithPresence()
	return value.legacy(), err
}

// stateWithPresence retrieves one native snapshot with nullable fields intact.
func (t *AgentTurn) stateWithPresence() (*agentTurnStateWithPresence, error) {
	defer runtime.KeepAlive(t)
	return agentGetter(agentTurnOf(t), func(p *C.struct_CAgentTurn, j **C.char, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.boxlite_agent_turn_state(p, j, e)
	}, parseAgentTurnStateWithPresence)
}

func (t *AgentTurn) Wait(ctx context.Context, options AgentWaitOptions) (*AgentResult, error) {
	defer runtime.KeepAlive(t)
	opts := C.struct_CAgentWaitOptions{timeout_seconds: -1}
	if options.Timeout != nil && *options.Timeout >= 0 {
		opts.timeout_seconds = C.double(options.Timeout.Seconds())
	}
	var wait *C.struct_CAgentWait
	defer func() { C.boxlite_agent_wait_free(wait) }()
	return agentJSONCall(ctx, agentTurnOf(t), func(p *C.struct_CAgentTurn, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_wait(p, &opts, &wait, token, e)
	}, parseAgentResult)
}
func (t *AgentTurn) Steer(ctx context.Context, text string, options AgentControlOptions) (*AgentSteeringReceipt, error) {
	defer runtime.KeepAlive(t)
	var args agentArguments
	defer args.free()
	input := args.string(text, "text", false)
	opts := args.control(options)
	if args.err != nil {
		return nil, args.err
	}
	return agentJSONCall(ctx, agentTurnOf(t), func(p *C.struct_CAgentTurn, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_steer(p, input, &opts, token, e)
	}, parseAgentReceipt)
}
func (t *AgentTurn) Interrupt(ctx context.Context, options AgentControlOptions) error {
	defer runtime.KeepAlive(t)
	var args agentArguments
	defer args.free()
	opts := args.control(options)
	if args.err != nil {
		return args.err
	}
	_, err := agentCall[[]byte](ctx, agentTurnOf(t), func(p *C.struct_CAgentTurn, token C.uintptr_t, e *C.CBoxliteError) C.enum_BoxliteErrorCode {
		return C.go_agent_interrupt(p, &opts, token, e)
	}, nil)
	return err
}
