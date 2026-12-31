package boxlite

import "encoding/json"

// AgentPageOptions pages Agent.Items and Agents.List. A zero PageSize selects
// 50 of at most 100; an empty PageToken reads the newest page.
type AgentPageOptions struct {
	PageSize  uint32
	PageToken string
}

type AgentItemType string

const (
	AgentItemUserMessage  AgentItemType = "user_message"
	AgentItemAgentMessage AgentItemType = "agent_message"
	AgentItemReasoning    AgentItemType = "reasoning"
	AgentItemToolCall     AgentItemType = "tool_call"
	AgentItemPlan         AgentItemType = "plan"
	AgentItemCompaction   AgentItemType = "compaction"
)

type AgentItemStatus string

// Completed and failed items are final.
const (
	AgentItemPending    AgentItemStatus = "pending"
	AgentItemInProgress AgentItemStatus = "in_progress"
	AgentItemCompleted  AgentItemStatus = "completed"
	AgentItemFailed     AgentItemStatus = "failed"
)

// AgentItem is one message, reasoning block, tool call, plan or compaction
// marker. ID is stable across reads. Nil fields do not apply to the type.
type AgentItem struct {
	ID       string           `json:"id"`
	TurnID   *string          `json:"turn_id"`
	ParentID *string          `json:"parent_id"`
	Type     AgentItemType    `json:"type"`
	Status   AgentItemStatus  `json:"status"`
	Text     *string          `json:"text"`
	Tool     *AgentToolCall   `json:"tool"`
	Plan     []AgentPlanEntry `json:"plan"`
	Error    *AgentItemError  `json:"error"`
	// Truncated reports that content was cut to keep the item within its bounds.
	Truncated bool `json:"truncated"`
}

// AgentToolCall describes a tool call. Kind is an Agent Client Protocol tool kind.
type AgentToolCall struct {
	Name    string            `json:"name"`
	Kind    string            `json:"kind"`
	Title   *string           `json:"title"`
	Input   json.RawMessage   `json:"input"`
	Output  *string           `json:"output"`
	Changes []AgentFileChange `json:"changes"`
}

// AgentFileChange is one changed file. Patch is nil when it was cut.
type AgentFileChange struct {
	Kind    string  `json:"kind"`
	Path    string  `json:"path"`
	OldPath *string `json:"old_path"`
	Patch   *string `json:"patch"`
}

type AgentPlanEntry struct {
	Content string `json:"content"`
	Status  string `json:"status"`
}

type AgentItemError struct {
	Message string `json:"message"`
}

// AgentItemPage holds items newest first. A page may be short, or empty, and
// still have a next page; a nil NextPageToken ends the conversation.
type AgentItemPage struct {
	Items []AgentItem `json:"items"`
	// Turns are those of Items, newest first, without one that an earlier page
	// listed. The newest page starts with the turns that still wait.
	Turns         []AgentTurnSummary `json:"turns"`
	NextPageToken *string            `json:"next_page_token"`
}

// AgentTurnSummary tells whether one turn waits, runs, or how it ended.
type AgentTurnSummary struct {
	// ID is the TurnID of its items.
	ID string `json:"id"`
	// Status is unknown when the page cannot tell.
	Status AgentTurnStatus `json:"status"`
	// Text is the message of a queued turn, which is not an item yet.
	Text *string `json:"text"`
	// Error tells why a failed turn failed.
	Error *string `json:"error"`
}

// AgentSummary is one conversation; pass ID to Agents.Get.
type AgentSummary struct {
	ID    string  `json:"id"`
	Agent string  `json:"agent"`
	Title *string `json:"title"`
}

type AgentPage struct {
	Agents        []AgentSummary `json:"agents"`
	NextPageToken *string        `json:"next_page_token"`
}

func parseAgentItemPage(data []byte) (*AgentItemPage, error) {
	page := &AgentItemPage{}
	if err := decodeAgentRecord(data, page); err != nil {
		return nil, err
	}
	page.Items = agentSlice(page.Items)
	page.Turns = agentSlice(page.Turns)
	for i := range page.Turns {
		page.Turns[i].Status = agentTurnStatus(string(page.Turns[i].Status))
	}
	return page, nil
}

func parseAgentModels(data []byte) ([]AgentModel, error) {
	var record struct {
		Models []AgentModel `json:"models"`
	}
	if err := decodeAgentRecord(data, &record); err != nil {
		return nil, err
	}
	for i := range record.Models {
		record.Models[i].ReasoningLevels = agentSlice(record.Models[i].ReasoningLevels)
	}
	return agentSlice(record.Models), nil
}

func parseAgentPage(data []byte) (*AgentPage, error) {
	page := &AgentPage{}
	if err := decodeAgentRecord(data, page); err != nil {
		return nil, err
	}
	page.Agents = agentSlice(page.Agents)
	return page, nil
}
