//go:build boxlite_runner

package boxlite

import "context"

// Runner forwards nullable wire fields through these build-specific accessors.
// Ordinary SDK consumers use Create, Config, State and Events.
type (
	AgentConfigWithPresence        = agentConfigWithPresence
	AgentCreateOptionsWithPresence = agentCreateOptionsWithPresence
	AgentEventStreamWithPresence   = agentEventStreamWithPresence
	AgentEventWithPresence         = agentEventWithPresence
	AgentEventsOptionsWithPresence = agentEventsOptionsWithPresence
	AgentResultWithPresence        = agentResultWithPresence
	AgentStateWithPresence         = agentStateWithPresence
	AgentTurnStateWithPresence     = agentTurnStateWithPresence
)

// ID returns the session identity captured during handle adoption.
func (a *Agent) ID() string {
	if a == nil {
		return ""
	}
	return a.id
}

// Implementation returns the adapter name captured with the session ID.
func (a *Agent) Implementation() string {
	if a == nil {
		return ""
	}
	return a.implementation
}

func (a *Agents) CreateWithPresence(ctx context.Context, agent string, options AgentCreateOptionsWithPresence) (*Agent, error) {
	return a.createWithPresence(ctx, agent, options)
}

func (a *Agent) ConfigWithPresence() (*AgentConfigWithPresence, error) {
	return a.configWithPresence()
}

func (a *Agent) StateWithPresence() (*AgentStateWithPresence, error) {
	return a.stateWithPresence()
}

func (a *Agent) GetStateWithPresence(ctx context.Context) (*AgentStateWithPresence, error) {
	return a.getStateWithPresence(ctx)
}

func (t *AgentTurn) StateWithPresence() (*AgentTurnStateWithPresence, error) {
	return t.stateWithPresence()
}

func (a *Agent) EventsWithPresence(ctx context.Context, options AgentEventsOptionsWithPresence) (AgentEventStreamWithPresence, error) {
	return a.eventsWithPresence(ctx, options)
}

func (t *AgentTurn) EventsWithPresence(ctx context.Context, options AgentEventsOptionsWithPresence) (AgentEventStreamWithPresence, error) {
	return t.eventsWithPresence(ctx, options)
}
