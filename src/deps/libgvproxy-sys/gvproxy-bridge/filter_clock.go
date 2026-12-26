package main

import (
	"math/rand"
	"sync"
	"time"

	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// The pinned netstack starts exactly one self-resetting conntrack timer
// on the first filter update. Stack.Destroy does not stop that timer.
// Scope this clock to IPTables, leaving TCP and NIC timers untouched.
type filterClock struct {
	tcpip.Clock
	tables  *stack.IPTables
	mu      sync.Mutex
	timer   tcpip.Timer
	stopped bool
	reap    func()
}

func (c *filterClock) defaults(clock tcpip.Clock, rng *rand.Rand) *stack.IPTables {
	c.Clock = clock
	c.tables = stack.DefaultTables(c, rng)
	return c.tables
}

func (c *filterClock) AfterFunc(d time.Duration, f func()) tcpip.Timer {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !c.stopped {
		c.reap = f
	}
	c.timer = c.Clock.AfterFunc(d, c.fire)
	if c.stopped {
		c.timer.Stop()
	}
	return c.timer
}

func (c *filterClock) fire() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.stopped {
		return
	}
	// ReplaceTable publishes its timer under the tables write lock.
	// Acquire the corresponding read lock before its first callback.
	c.tables.GetTable(stack.FilterID, false)
	c.reap()
}

func (c *filterClock) stop() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.stopped = true
	// Stop may leave an expired callback queued. Detach its references
	// to the filter table and the network immediately.
	c.reap = nil
	c.tables = nil
	if c.timer != nil {
		c.timer.Stop()
	}
}
