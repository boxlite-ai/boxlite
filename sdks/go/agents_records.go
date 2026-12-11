package boxlite

import (
	"bytes"
	"encoding/json"
	"unicode/utf8"
)

type agentReceiptRecord struct {
	ID     string `json:"id"`
	TurnID string `json:"turn_id"`
	Status string `json:"status"`
}

func (r agentReceiptRecord) value() AgentSteeringReceipt {
	status := AgentSteeringStatus(r.Status)
	switch status {
	case AgentSteeringAccepted, AgentSteeringApplied, AgentSteeringUnused:
	default:
		status = AgentSteeringUnknown
	}
	return AgentSteeringReceipt{ID: r.ID, TurnID: r.TurnID, Status: status}
}

type agentResultRecord struct {
	TurnID    string          `json:"turn_id"`
	Status    string          `json:"status"`
	Outcome   *AgentOutcome   `json:"outcome"`
	Text      *string         `json:"text"`
	Data      json.RawMessage `json:"data"`
	Artifacts []string        `json:"artifacts"`
	Usage     json.RawMessage `json:"usage"`
	Error     *string         `json:"error"`
}

func (r agentResultRecord) value() *agentResultWithPresence {
	return &agentResultWithPresence{
		TurnID: r.TurnID, Status: agentTurnStatus(r.Status), Outcome: r.Outcome, Text: r.Text,
		Data: agentRaw(r.Data), Artifacts: agentSlice(r.Artifacts), Usage: agentRaw(r.Usage), Error: r.Error,
	}
}

type agentRequestRecord struct {
	ID     string `json:"id"`
	TurnID string `json:"turn_id"`
	Kind   struct {
		Type      string          `json:"type"`
		Text      string          `json:"text"`
		Schema    json.RawMessage `json:"schema"`
		Tool      string          `json:"tool"`
		Arguments json.RawMessage `json:"arguments"`
	} `json:"kind"`
}

func agentRequests(records []agentRequestRecord) ([]AgentRequest, error) {
	requests := make([]AgentRequest, 0, len(records))
	for _, record := range records {
		var kind AgentRequestKind
		switch record.Kind.Type {
		case "question":
			kind = AgentQuestion{Text: record.Kind.Text, Schema: agentRaw(record.Kind.Schema)}
		case "permission":
			kind = AgentPermission{Tool: record.Kind.Tool, Arguments: record.Kind.Arguments}
		default:
			return nil, agentJSONError(ErrInternal, "unknown agent request kind")
		}
		requests = append(requests, AgentRequest{ID: record.ID, TurnID: record.TurnID, Kind: kind})
	}
	return requests, nil
}

type agentSnapshotRecord struct {
	ID       string               `json:"id"`
	Status   string               `json:"status"`
	Cursor   *string              `json:"cursor"`
	Requests []agentRequestRecord `json:"requests"`
	Steering []agentReceiptRecord `json:"steering"`
}

func (r agentSnapshotRecord) receipts() []AgentSteeringReceipt {
	receipts := make([]AgentSteeringReceipt, 0, len(r.Steering))
	for _, receipt := range r.Steering {
		receipts = append(receipts, receipt.value())
	}
	return receipts
}

func parseAgentStateWithPresence(data []byte) (*agentStateWithPresence, error) {
	var record struct {
		agentSnapshotRecord
		ActiveTurnID  *string  `json:"active_turn_id"`
		QueuedTurnIDs []string `json:"queued_turn_ids"`
	}
	if err := decodeAgentRecord(data, &record); err != nil {
		return nil, err
	}
	requests, err := agentRequests(record.Requests)
	if err != nil {
		return nil, err
	}
	status := AgentStatus(record.Status)
	switch status {
	case AgentReady, AgentBusy, AgentClosing, AgentClosed:
	default:
		status = AgentUnknown
	}
	return &agentStateWithPresence{
		ID: record.ID, Status: status, Cursor: record.Cursor, ActiveTurnID: record.ActiveTurnID,
		QueuedTurnIDs: agentSlice(record.QueuedTurnIDs), Requests: requests, Steering: record.receipts(),
	}, nil
}

func parseAgentTurnStateWithPresence(data []byte) (*agentTurnStateWithPresence, error) {
	var record struct {
		agentSnapshotRecord
		AgentID string             `json:"agent_id"`
		Result  *agentResultRecord `json:"result"`
	}
	if err := decodeAgentRecord(data, &record); err != nil {
		return nil, err
	}
	requests, err := agentRequests(record.Requests)
	if err != nil {
		return nil, err
	}
	state := &agentTurnStateWithPresence{
		ID: record.ID, AgentID: record.AgentID, Status: agentTurnStatus(record.Status), Cursor: record.Cursor,
		Requests: requests, Steering: record.receipts(),
	}
	if record.Result != nil {
		state.Result = record.Result.value()
	}
	return state, nil
}

func parseAgentResult(data []byte) (*AgentResult, error) {
	var record agentResultRecord
	if err := decodeAgentRecord(data, &record); err != nil {
		return nil, err
	}
	return record.value().legacy(), nil
}

func nonemptyAgentString(s string) *string {
	if s == "" {
		return nil
	}
	return &s
}

func agentStringValue[T ~string](s *T) T {
	if s == nil {
		return ""
	}
	return *s
}

func (r *agentResultWithPresence) legacy() *AgentResult {
	if r == nil {
		return nil
	}
	return &AgentResult{
		TurnID: r.TurnID, Status: r.Status, Outcome: agentStringValue(r.Outcome),
		Text: agentStringValue(r.Text), Error: agentStringValue(r.Error),
		Data: r.Data, Artifacts: r.Artifacts, Usage: r.Usage,
	}
}

func (s *agentStateWithPresence) legacy() *AgentState {
	if s == nil {
		return nil
	}
	return &AgentState{
		ID: s.ID, Status: s.Status, Cursor: agentStringValue(s.Cursor), ActiveTurnID: agentStringValue(s.ActiveTurnID),
		QueuedTurnIDs: s.QueuedTurnIDs, Requests: s.Requests, Steering: s.Steering,
	}
}

func (s *agentTurnStateWithPresence) legacy() *AgentTurnState {
	if s == nil {
		return nil
	}
	return &AgentTurnState{
		ID: s.ID, AgentID: s.AgentID, Status: s.Status, Cursor: agentStringValue(s.Cursor),
		Result: s.Result.legacy(), Requests: s.Requests, Steering: s.Steering,
	}
}

func parseAgentReceipt(data []byte) (*AgentSteeringReceipt, error) {
	var record agentReceiptRecord
	if err := decodeAgentRecord(data, &record); err != nil {
		return nil, err
	}
	receipt := record.value()
	return &receipt, nil
}

func parseAgentRequests(data []byte) ([]AgentRequest, error) {
	data = bytes.TrimSpace(data)
	var records []agentRequestRecord
	if len(data) == 0 || data[0] != '[' || !utf8.Valid(data) {
		return nil, agentJSONError(ErrInternal, "expected an agent request array")
	}
	if err := json.Unmarshal(data, &records); err != nil {
		return nil, agentJSONError(ErrInternal, "invalid agent request record: "+err.Error())
	}
	return agentRequests(records)
}

// AgentEventDecodeError reports an invalid outer event record. Next consumes
// the record; callers may continue reading from the same subscription.
type AgentEventDecodeError struct {
	cause Error
}

func (e *AgentEventDecodeError) Error() string { return e.cause.Error() }
func (e *AgentEventDecodeError) Unwrap() error { return &e.cause }

func eventDecodeError(reason string) error {
	return &AgentEventDecodeError{cause: Error{Code: ErrInternal, Message: "agent event: " + reason}}
}

func parseAgentEventWithPresence(data []byte) (*agentEventWithPresence, error) {
	var fields map[string]json.RawMessage
	if !utf8.Valid(data) || json.Unmarshal(data, &fields) != nil || fields == nil {
		return nil, eventDecodeError("expected a valid UTF-8 JSON object")
	}
	event := &agentEventWithPresence{}
	for _, f := range []struct {
		name     string
		dest     any
		nullable bool
	}{
		{"cursor", &event.Cursor, true}, {"agent_id", &event.AgentID, false}, {"turn_id", &event.TurnID, true}, {"kind", &event.Kind, false},
	} {
		raw, ok := fields[f.name]
		if !ok {
			return nil, eventDecodeError("missing required field " + f.name)
		}
		if f.nullable && bytes.Equal(raw, []byte("null")) {
			continue
		}
		if raw[0] != '"' || json.Unmarshal(raw, f.dest) != nil {
			reason := " must be a string"
			if f.nullable {
				reason += " or null"
			}
			return nil, eventDecodeError(f.name + reason)
		}
	}
	event.Data = fields["data"]
	if event.Data == nil {
		return nil, eventDecodeError("missing required field data")
	}
	return event, nil
}

func (e *agentEventWithPresence) legacy() *AgentEvent {
	if e == nil {
		return nil
	}
	return &AgentEvent{
		Cursor: agentStringValue(e.Cursor), TurnID: agentStringValue(e.TurnID),
		AgentID: e.AgentID, Kind: e.Kind, Data: e.Data,
	}
}

func agentTurnStatus(value string) AgentTurnStatus {
	status := AgentTurnStatus(value)
	switch status {
	case AgentTurnQueued, AgentTurnRunning, AgentTurnWaitingInput, AgentTurnInterrupting, AgentTurnCompleted, AgentTurnCancelled, AgentTurnFailed:
		return status
	default:
		return AgentTurnUnknown
	}
}
