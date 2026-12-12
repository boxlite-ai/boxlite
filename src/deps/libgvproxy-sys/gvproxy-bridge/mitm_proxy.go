package main

import (
	"context"
	"crypto/tls"
	"net"
	"net/http"
	"net/http/httputil"
	"sync"
	"time"

	logrus "github.com/sirupsen/logrus"
	"golang.org/x/net/http2"
)

// upstreamDialTimeout bounds one upstream connection attempt end to end. A var
// rather than a const only so tests can shorten it.
var upstreamDialTimeout = 30 * time.Second

// mitmAndForward handles a MITM'd connection: TLS termination, reverse proxy, secret header injection.
// dial opens each upstream transport connection; the forwarder binds it to
// the peeked hostname, so the credential travels to the host the name resolves
// to, never to an address the guest picked.
// upstreamTLSConfig overrides the TLS config for upstream connections (nil = system defaults).
func mitmAndForward(guestConn net.Conn, hostname string, dial upstreamDial, ca *BoxCA, secrets []SecretConfig, upstreamTLSConfig ...*tls.Config) {
	mitmForward(guestConn, hostname, dial, ca, secrets, nil, upstreamTLSConfig...)
}

func mitmForward(guestConn net.Conn, hostname string, dial upstreamDial, ca *BoxCA, secrets []SecretConfig, setup context.Context, upstreamTLSConfig ...*tls.Config) {
	var guestClosed context.Context
	if setup != nil {
		var notify context.CancelFunc
		guestClosed, notify = context.WithCancel(context.Background())
		defer notify()
		guestConn = mitmGuestConn{Conn: guestConn, onClose: notify}
	}
	cert, err := ca.GenerateHostCert(hostname)
	if err != nil {
		logrus.WithError(err).WithField("hostname", hostname).Error("MITM: cert generation failed")
		guestConn.Close()
		return
	}

	tlsGuest := tls.Server(guestConn, &tls.Config{
		GetCertificate: func(*tls.ClientHelloInfo) (*tls.Certificate, error) {
			return cert, nil
		},
		NextProtos: []string{"h2", "http/1.1"},
	})

	upstreamTransport := &http.Transport{
		ForceAttemptHTTP2: true,
		TLSClientConfig:   resolveUpstreamTLS(hostname, upstreamTLSConfig...),
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			return dial(ctx)
		},
	}
	if setup != nil {
		var admitted bool
		var admission sync.Mutex
		stop := context.AfterFunc(setup, func() {
			admission.Lock()
			defer admission.Unlock()
			if !admitted {
				guestConn.Close()
			}
		})
		defer stop()
		defer upstreamTransport.CloseIdleConnections()
		config := upstreamTransport.TLSClientConfig.Clone()
		config.NextProtos = []string{"h2", "http/1.1"}
		upstreamTransport.DialTLSContext = func(ctx context.Context, _, _ string) (net.Conn, error) {
			deadline := time.Now().Add(upstreamDialTimeout)
			admission.Lock()
			initial := !admitted
			admission.Unlock()
			if initial {
				deadline, _ = setup.Deadline()
			}
			attempt, cancel := context.WithDeadline(ctx, deadline)
			defer cancel()
			if initial {
				stopCancel := context.AfterFunc(setup, cancel)
				defer stopCancel()
			}
			socket, err := dial(attempt)
			if err != nil {
				return nil, err
			}
			bindCloudPeer(socket, guestConn)
			client := tls.Client(socket, config)
			err = client.HandshakeContext(attempt)
			admission.Lock()
			if err == nil {
				err = attempt.Err()
			}
			if err == nil && !time.Now().Before(deadline) {
				err = context.DeadlineExceeded
			}
			if err == nil {
				admitted = true
			}
			admission.Unlock()
			if err != nil {
				socket.Close()
				return nil, err
			}
			return client, nil
		}
	}

	proxy := &httputil.ReverseProxy{
		// Rewrite runs after hop-by-hop headers are stripped, so a guest's
		// `Connection: Authorization` cannot remove an injected header.
		Rewrite: func(pr *httputil.ProxyRequest) {
			pr.Out.URL.Scheme = "https"
			pr.Out.URL.Host = hostname
			pr.Out.Host = hostname // HTTP/1.1 Host header must match
			pr.Out.URL.RawQuery = pr.In.URL.RawQuery
			// Check the incoming headers: Rewrite has already stripped hop-by-hop
			// headers from Out, but In retains the guest's authentication intent.
			injectSecretHeaders(pr.Out, pr.In.Header, secrets)
		},
		Transport:     upstreamTransport,
		FlushInterval: -1,
		ErrorHandler: func(w http.ResponseWriter, r *http.Request, err error) {
			logrus.WithFields(logrus.Fields{
				"hostname": hostname,
				"path":     r.URL.Path,
				"error":    err,
			}).Warn("MITM: upstream error")
			w.WriteHeader(http.StatusBadGateway)
		},
	}

	handshakeCtx := context.Background()
	if setup != nil {
		handshakeCtx = setup
	}
	if err := tlsGuest.HandshakeContext(handshakeCtx); err != nil {
		logrus.WithError(err).WithField("hostname", hostname).Debug("MITM: TLS handshake failed")
		guestConn.Close()
		return
	}

	if tlsGuest.ConnectionState().NegotiatedProtocol == "h2" {
		h2srv := &http2.Server{}
		h2srv.ServeConn(tlsGuest, &http2.ServeConnOpts{Handler: proxy})
	} else {
		// HTTP/1.1: use http.Server with a proper shutdown mechanism.
		// After the single connection closes, shut down the server to avoid
		// leaking a goroutine blocked in Accept().
		listener := newSingleConnListener(tlsGuest)
		srv := &http.Server{Handler: proxy}
		if guestClosed != nil {
			// An upgraded HTTP connection closes outside http.Server.
			stop := context.AfterFunc(guestClosed, func() { _ = listener.Close() })
			defer stop()
		}
		srv.Serve(listener) //nolint:errcheck
		// Serve returns when the connection closes — shut down to release resources
		srv.Close()
	}
}

type mitmGuestConn struct {
	net.Conn
	onClose context.CancelFunc
}

func (c mitmGuestConn) Close() error {
	defer c.onClose()
	return c.Conn.Close()
}

// singleConnListener serves exactly one pre-accepted connection as a net.Listener.
type singleConnListener struct {
	ch        chan net.Conn
	addr      net.Addr
	closed    chan struct{}
	closeOnce sync.Once
}

func newSingleConnListener(conn net.Conn) *singleConnListener {
	l := &singleConnListener{
		ch:     make(chan net.Conn, 1),
		addr:   conn.LocalAddr(),
		closed: make(chan struct{}),
	}
	l.ch <- conn
	return l
}

func (l *singleConnListener) Accept() (net.Conn, error) {
	select {
	case conn := <-l.ch:
		return conn, nil
	case <-l.closed:
		return nil, net.ErrClosed
	}
}

func (l *singleConnListener) Close() error {
	l.closeOnce.Do(func() { close(l.closed) })
	return nil
}

func (l *singleConnListener) Addr() net.Addr { return l.addr }
