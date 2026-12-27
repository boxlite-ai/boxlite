package main

import (
	"context"
	"net"
	"sync"
)

// A route owns short-lived setup work, never the established TCP stream.
// A retained MITM callback must obtain fresh admission on every upstream dial.
type routeWork struct {
	mu      sync.Mutex
	active  map[context.Context]context.CancelFunc
	drained chan struct{}
}

func (w *routeWork) begin(parent context.Context) (context.Context, func(), error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.drained != nil {
		return nil, nil, context.Canceled
	}
	if err := parent.Err(); err != nil {
		return nil, nil, err
	}
	if w.active == nil {
		w.active = make(map[context.Context]context.CancelFunc)
	}
	ctx, cancel := context.WithCancel(parent)
	w.active[ctx] = cancel
	return ctx, func() {
		cancel()
		w.mu.Lock()
		defer w.mu.Unlock()
		delete(w.active, ctx)
		if w.drained != nil && len(w.active) == 0 {
			close(w.drained)
		}
	}, nil
}

func (w *routeWork) resolve(ctx context.Context, work *dnsLookupWork, host string, resolve resolveFunc) ([]net.IP, error) {
	ctx, done, err := w.begin(ctx)
	if err != nil {
		return nil, err
	}
	defer done()
	if work != nil {
		lookup, release, err := work.begin(ctx)
		if err != nil {
			return nil, err
		}
		defer release()
		ctx = lookup
	}
	ips, err := resolve(ctx, host)
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	return ips, err
}

// The guest handshake must finish before retirement wins this lock.
// An established stream no longer participates in the setup drain.
func (w *routeWork) acceptStream() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.drained == nil
}

func (w *routeWork) seal() <-chan struct{} {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.drained == nil {
		w.drained = make(chan struct{})
		for _, cancel := range w.active {
			cancel()
		}
		if len(w.active) == 0 {
			close(w.drained)
		}
	}
	return w.drained
}

// The connector consumes credentials only during tunnel setup. Both business
// TCP and DoH must enter here, including retries on a captured dialer.
func (r *proxyDNSResolver) open(ctx context.Context, target egressTarget) (net.Conn, error) {
	setup, done, err := r.handshakes.begin(ctx)
	if err != nil {
		return nil, err
	}
	defer done()
	return r.connect(setup, target)
}

func (s *outboundSnapshot) retire(ctx context.Context, next *proxyDNSResolver) error {
	ctx, cancel := context.WithTimeout(ctx, udpCutoverTimeout)
	defer cancel()
	if s.udpRelay != nil {
		s.udpRelay.seal()
	}
	lookups := s.lookups.seal()
	s.dnsReplies.seal()
	if s.proxyDNS != nil && s.proxyDNS != next {
		select {
		case <-s.proxyDNS.handshakes.seal():
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	select {
	case <-lookups:
		if err := s.dnsReplies.wait(ctx); err != nil {
			return err
		}
		if s.udpRelay != nil {
			return s.udpRelay.generation.wait(ctx)
		}
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}
