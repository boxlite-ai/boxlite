package main

import "sync"

// Each enabled interval owns one admission check. A disable invalidates it
// before the NIC operation, including when the NIC operation fails.
type deliveryGate struct {
	mu         sync.Mutex
	generation uint64
	current    func() bool
}

func (g *deliveryGate) Capture() func() bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.current == nil {
		return func() bool { return false }
	}
	return g.current
}

func (g *deliveryGate) SetEnabled(enabled bool) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if enabled && g.current == nil {
		g.generation++
		stamp := g.generation
		g.current = func() bool {
			g.mu.Lock()
			defer g.mu.Unlock()
			return g.current != nil && stamp == g.generation
		}
	}
	if !enabled {
		g.current = nil
	}
}
