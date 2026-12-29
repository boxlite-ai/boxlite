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
	mitmAndForwardContext(context.Background(), guestConn, hostname, dial, ca, secrets, upstreamTLSConfig...)
}

func mitmAndForwardContext(parent context.Context, guestConn net.Conn, hostname string, dial upstreamDial, ca *BoxCA, secrets []SecretConfig, upstreamTLSConfig ...*tls.Config) {
	lifetime, cancel := context.WithCancel(parent)
	defer cancel()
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
			dialCtx, stopDial := context.WithCancel(ctx)
			defer stopDial()
			stop := context.AfterFunc(lifetime, stopDial)
			defer stop()
			conn, err := dial(dialCtx)
			if err == nil {
				bindCloudPeer(conn, guestConn)
			}
			return conn, err
		},
	}

	defer upstreamTransport.CloseIdleConnections()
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

	if err := tlsGuest.HandshakeContext(lifetime); err != nil {
		logrus.WithError(err).WithField("hostname", hostname).Debug("MITM: TLS handshake failed")
		guestConn.Close()
		return
	}

	if tlsGuest.ConnectionState().NegotiatedProtocol == "h2" {
		h2srv := &http2.Server{}
		h2srv.ServeConn(tlsGuest, &http2.ServeConnOpts{Handler: proxy, Context: lifetime})
	} else {
		// Wake the second Accept when the only HTTP/1.1 connection ends.
		listener := newSingleConnListener(tlsGuest)
		var handlers sync.WaitGroup
		srv := &http.Server{
			Handler: http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
				handlers.Add(1)
				defer handlers.Done()
				proxy.ServeHTTP(w, req)
			}),
			BaseContext: func(net.Listener) context.Context { return lifetime },
			ConnState: func(_ net.Conn, state http.ConnState) {
				if state == http.StateClosed || state == http.StateHijacked {
					listener.Close()
				}
			},
		}
		_ = srv.Serve(listener)
		// Hijack stops HTTP admission while the handler still relays both
		// directions. Preserve its request context until the relay exits.
		handlers.Wait()
		_ = srv.Close()
	}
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
