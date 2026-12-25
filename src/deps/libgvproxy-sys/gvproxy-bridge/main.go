package main

/*
#include <stdlib.h>

typedef void (*log_callback_fn)(int level, const char* message);

static void call_rust_log_callback(void* callback, int level, const char* msg) {
	if (callback != NULL) {
		((log_callback_fn)callback)(level, msg);
	}
}
*/
import "C"
import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"runtime"
	"runtime/debug"
	"sync"
	"time"
	"unsafe"

	"github.com/containers/gvisor-tap-vsock/pkg/types"
	logrus "github.com/sirupsen/logrus"
)

// Log level constants (match Rust tracing)
const (
	LogLevelTrace = 0
	LogLevelDebug = 1
	LogLevelInfo  = 2
	LogLevelWarn  = 3
	LogLevelError = 4
)

// RustTracingLogrusHook forwards logrus logs directly to Rust tracing
type RustTracingLogrusHook struct{}

func (h *RustTracingLogrusHook) Levels() []logrus.Level {
	return logrus.AllLevels
}

func (h *RustTracingLogrusHook) Fire(entry *logrus.Entry) error {
	callbackMu.RLock()
	callback := rustLogCallback
	callbackMu.RUnlock()

	if callback == nil {
		return nil // No callback registered, skip
	}

	// Build message with fields
	buf := make([]byte, 0, 256)
	buf = append(buf, entry.Message...)

	// Add logrus fields as key=value pairs
	for k, v := range entry.Data {
		buf = append(buf, ' ')
		buf = append(buf, k...)
		buf = append(buf, '=')
		buf = append(buf, fmt.Sprint(v)...)
	}

	// Map logrus level to Rust level
	var rustLevel int
	switch entry.Level {
	case logrus.TraceLevel:
		rustLevel = LogLevelTrace
	case logrus.DebugLevel:
		rustLevel = LogLevelDebug
	case logrus.InfoLevel:
		rustLevel = LogLevelInfo
	case logrus.WarnLevel:
		rustLevel = LogLevelWarn
	case logrus.ErrorLevel, logrus.FatalLevel, logrus.PanicLevel:
		rustLevel = LogLevelError
	default:
		rustLevel = LogLevelInfo
	}

	// Call Rust callback
	cMsg := C.CString(string(buf))
	C.call_rust_log_callback(callback, C.int(rustLevel), cMsg)
	C.free(unsafe.Pointer(cMsg))

	return nil
}

// RustTracingWriter redirects standard log package output to Rust tracing
type RustTracingWriter struct{}

func (w *RustTracingWriter) Write(p []byte) (n int, err error) {
	callbackMu.RLock()
	callback := rustLogCallback
	callbackMu.RUnlock()

	if callback == nil {
		return len(p), nil // No callback registered, discard
	}

	// Standard log package messages are typically info level
	// Remove trailing newline if present
	msg := string(p)
	if len(msg) > 0 && msg[len(msg)-1] == '\n' {
		msg = msg[:len(msg)-1]
	}

	// Call Rust callback with info level
	cMsg := C.CString(msg)
	C.call_rust_log_callback(callback, C.int(LogLevelInfo), cMsg)
	C.free(unsafe.Pointer(cMsg))

	return len(p), nil
}

// Global callback management
var (
	rustLogCallback unsafe.Pointer
	callbackMu      sync.RWMutex
)

//export gvproxy_set_log_callback
func gvproxy_set_log_callback(callback unsafe.Pointer) {
	callbackMu.Lock()
	rustLogCallback = callback
	callbackMu.Unlock()

	if callback != nil {
		// Forward all logrus logs to Rust tracing
		logrus.SetLevel(logrus.TraceLevel) // Enable trace level to support RUST_LOG=gvproxy=trace
		logrus.SetFormatter(&logrus.TextFormatter{
			DisableTimestamp: true, // Rust tracing adds its own timestamp
			DisableColors:    true,
		})
		logrus.SetOutput(io.Discard) // Discard direct output, only use hook to forward to Rust
		logrus.AddHook(&RustTracingLogrusHook{})

		// Redirect standard log package to Rust tracing
		log.SetOutput(&RustTracingWriter{})
		log.SetFlags(0) // Rust tracing adds its own timestamp and prefix
	} else {
		// Reset logrus to default
		logrus.SetLevel(logrus.InfoLevel)
		logrus.SetFormatter(&logrus.TextFormatter{})
		logrus.SetOutput(os.Stderr)

		// Reset standard log package
		log.SetOutput(os.Stderr)
		log.SetFlags(log.LstdFlags)
	}
}

// DNSRecord represents an exact A record within a local DNS zone.
type DNSRecord struct {
	Name string `json:"name"`
	IP   string `json:"ip"`
}

// DNSZone represents a local DNS zone configuration
// These are local DNS records served by the gateway's embedded DNS server.
// Queries not matching any zone are forwarded to the host's system DNS.
type DNSZone struct {
	Name      string      `json:"name"`              // Zone name (e.g., "myapp.local.", "." for root)
	Records   []DNSRecord `json:"records,omitempty"` // Exact A records within the zone
	DefaultIP string      `json:"default_ip"`        // Default IP for unmatched queries in this zone
}

// GvproxyConfig is the bridge startup wire object. Network settings mirror
// Rust's GvproxyConfig.
type GvproxyConfig struct {
	SocketPath       string         `json:"socket_path"`
	Subnet           string         `json:"subnet"`
	GatewayIP        string         `json:"gateway_ip"`
	GatewayMac       string         `json:"gateway_mac"`
	GuestIP          string         `json:"guest_ip"`
	HostIP           string         `json:"host_ip"`
	GuestMac         string         `json:"guest_mac"`
	MTU              uint16         `json:"mtu"`
	DNSZones         []DNSZone      `json:"dns_zones"`
	DNSSearchDomains []string       `json:"dns_search_domains"`
	Debug            bool           `json:"debug"`
	CaptureFile      *string        `json:"capture_file,omitempty"`
	AllowNet         []string       `json:"allow_net,omitempty"`
	DenyNet          []string       `json:"-"`
	OutboundDisabled bool           `json:"outbound_disabled,omitempty"`
	Secrets          []SecretConfig `json:"secrets,omitempty"`
	CACertPEM        string         `json:"ca_cert_pem,omitempty"`
	CAKeyPEM         string         `json:"ca_key_pem,omitempty"`
	// ControlSocketPath, when set, binds gvproxy's ServicesMux (dynamic port
	// forwarding / DNS / DHCP leases / stats / cam) to a host unix socket the
	// boxlite core dials. Empty => the services API is not exposed.
	ControlSocketPath string `json:"control_socket_path,omitempty"`

	// RateLimit, when set, shapes the guest link in both directions. Absent or
	// zero-sized in a direction means that direction is unlimited. See shaper.go.
	RateLimit *RateLimitConfig `json:"rate_limit,omitempty"`
}

// buildDNSZones converts the zones the caller configures (the
// host.boxlite.internal alias) into upstream's zone type, and that is all the
// box's DNS server serves beyond forwarding. allow_net does not touch DNS: it
// is enforced when the gateway dials (forked_tcp.go, egress_dialer.go), so a
// name outside the allowlist resolves like any other and is refused at
// connect. An earlier design sinkholed unlisted names here, which only ever
// covered A queries and so never closed the channel it appeared to.
func buildDNSZones(config GvproxyConfig) []types.Zone {
	dnsZones := make([]types.Zone, 0, len(config.DNSZones))
	for _, zone := range config.DNSZones {
		dnsZone := types.Zone{
			Name:      zone.Name,
			DefaultIP: net.ParseIP(zone.DefaultIP),
		}
		for _, record := range zone.Records {
			dnsZone.Records = append(dnsZone.Records, types.Record{
				Name: record.Name,
				IP:   net.ParseIP(record.IP),
			})
		}
		dnsZones = append(dnsZones, dnsZone)
	}
	return dnsZones
}

func buildTapConfig(config GvproxyConfig, protocol types.Protocol) *types.Configuration {
	nat := make(map[string]string)
	gatewayVirtualIPs := []string{config.GatewayIP}
	if config.HostIP != "" {
		nat[config.HostIP] = "127.0.0.1"
		if config.HostIP != config.GatewayIP {
			gatewayVirtualIPs = append(gatewayVirtualIPs, config.HostIP)
		}
	}

	return &types.Configuration{
		Debug:             config.Debug,
		MTU:               int(config.MTU),
		Subnet:            config.Subnet,
		GatewayIP:         config.GatewayIP,
		GatewayMacAddress: config.GatewayMac,
		DHCPStaticLeases: map[string]string{
			config.GuestIP: config.GuestMac,
		},
		Forwards:          make(map[string]string),
		NAT:               nat,
		GatewayVirtualIPs: gatewayVirtualIPs,
		Protocol:          protocol,
		DNS:               buildDNSZones(config),
		DNSSearchDomains:  config.DNSSearchDomains,
		CaptureFile:       "",
	}
}

var (
	instances   = make(map[int64]*GvproxyInstance)
	instancesMu sync.RWMutex
	nextID      int64 = 1
)

// On failure (return -1), the underlying error message is written to `*errOut`
// as a heap-allocated C string. Caller must free it via gvproxy_free_string.
// `errOut` may be nil if the caller doesn't want the message.
//
//export gvproxy_create
func gvproxy_create(configJSON *C.char, errOut **C.char) C.longlong {
	// setErr surfaces the underlying startup error back to the FFI caller so
	// the Rust runtime can include it in the user-visible BoxliteError instead
	// of reporting only an opaque "gvproxy_create failed".
	setErr := func(err error) {
		if errOut != nil {
			*errOut = C.CString(err.Error())
		}
	}

	goJSON := C.GoString(configJSON)

	var config GvproxyConfig
	if err := json.Unmarshal([]byte(goJSON), &config); err != nil {
		logrus.WithError(err).Error("Failed to parse gvproxy config")
		setErr(err)
		return -1
	}

	id, err := createNetwork(context.Background(), config)
	if err != nil {
		setErr(err)
		return -1
	}
	return C.longlong(id)
}

// Build synchronously. A handle becomes visible only after the policy and
// both sockets are ready. Every failure uses the same teardown as release.
func createNetwork(ctx context.Context, config GvproxyConfig) (int64, error) {
	if err := ctx.Err(); err != nil {
		return -1, err
	}
	if err := config.RateLimit.Validate(); err != nil {
		return -1, err
	}
	if config.SocketPath == "" {
		return -1, errors.New("socket_path is required in GvproxyConfig")
	}
	var ca *BoxCA
	var matcher *SecretHostMatcher
	if config.CACertPEM != "" && config.CAKeyPEM != "" {
		var err error
		ca, err = NewBoxCAFromPEM([]byte(config.CACertPEM), []byte(config.CAKeyPEM))
		if err != nil {
			return -1, fmt.Errorf("MITM: failed to parse CA from config: %w", err)
		}
		matcher = NewSecretHostMatcher(config.Secrets)
	}
	var protocol types.Protocol = types.QemuProtocol
	if runtime.GOOS == "darwin" {
		protocol = types.VfkitProtocol
	}
	tapConfig := buildTapConfig(config, protocol)
	if config.CaptureFile != nil {
		tapConfig.CaptureFile = *config.CaptureFile
	}

	n := &GvproxyInstance{done: make(chan struct{})}
	rollback := func(err error) (int64, error) { return -1, errors.Join(err, n.close()) }
	if err := n.data.bind(config.SocketPath, runtime.GOOS == "darwin"); err != nil {
		return rollback(fmt.Errorf("bind gvproxy data socket %q: %w", config.SocketPath, err))
	}
	if config.ControlSocketPath != "" {
		if err := n.control.bind(config.ControlSocketPath, false); err != nil {
			return rollback(fmt.Errorf("failed to bind gvproxy services socket %q: %w", config.ControlSocketPath, err))
		}
	}
	if err := ctx.Err(); err != nil {
		return rollback(err)
	}
	vn, err := newVirtualNetwork(tapConfig)
	if err != nil {
		return rollback(err)
	}
	n.vn = vn
	mode := "enabled"
	if config.OutboundDisabled {
		mode = "disabled"
	}
	policy, err := newOutboundPolicyController(vn, tapConfig, config.GuestIP, ca, matcher, outboundPolicy{Mode: mode, AllowNet: config.AllowNet, DenyNet: config.DenyNet}, egressTransport{})
	if err != nil {
		return rollback(fmt.Errorf("initialize outbound policy: %w", err))
	}
	var mux *http.ServeMux
	if n.control.listener != nil {
		mux = http.NewServeMux()
		mux.Handle("/", controlMux(vn.ServicesMux(), vn.DialContextTCP))
		mux.Handle("/network/outbound", policy)
	}
	// Commit startup under the registry lock. No worker can be missed
	// by a concurrent release, and rollback never waits under this lock.
	instancesMu.Lock()
	if err := ctx.Err(); err != nil {
		instancesMu.Unlock()
		return rollback(err)
	}
	n.id = nextID
	nextID++
	if mux != nil {
		n.serveControl(mux)
	}
	n.workers.Go(n.metrics)
	n.workers.Go(func() { n.serveGuest(config.RateLimit) })
	instances[n.id] = n
	instancesMu.Unlock()
	return n.id, nil
}

func (n *GvproxyInstance) metrics() {
	ticker := time.NewTicker(30 * time.Second)
	defer ticker.Stop()

	for {
		select {
		case <-n.vn.tasks.ctx.Done():
			return
		case <-ticker.C:
			var memStats runtime.MemStats
			runtime.ReadMemStats(&memStats)

			logrus.WithFields(logrus.Fields{
				"id":            n.id,
				"goroutines":    runtime.NumGoroutine(),
				"os_threads":    runtime.GOMAXPROCS(0),
				"cgo_calls":     runtime.NumCgoCall(),
				"heap_alloc_mb": memStats.Alloc / 1024 / 1024,
				"sys_mb":        memStats.Sys / 1024 / 1024,
				"num_gc":        memStats.NumGC,
			}).Info("gvproxy runtime metrics")
		}
	}
}

//export gvproxy_free_string
func gvproxy_free_string(str *C.char) {
	C.free(unsafe.Pointer(str))
}

//export gvproxy_destroy
func gvproxy_destroy(id C.longlong) C.int {
	return C.int(destroyNetwork(int64(id)))
}

//export gvproxy_get_stats
func gvproxy_get_stats(id C.longlong) *C.char {
	instancesMu.RLock()
	n := instances[int64(id)]
	instancesMu.RUnlock()
	if n == nil || !n.vn.tasks.enter() {
		return nil
	}
	defer n.vn.tasks.workers.Done()
	stats := n.vn.statsJSON()
	if stats == "" {
		return nil
	}

	// Explicit: CString allocates memory, caller must free it
	return C.CString(stats)
}

//export gvproxy_get_version
func gvproxy_get_version() *C.char {
	// Get gvisor-tap-vsock version from build info
	buildInfo, ok := debug.ReadBuildInfo()
	if !ok {
		return C.CString("unknown")
	}

	// Find gvisor-tap-vsock dependency
	for _, dep := range buildInfo.Deps {
		if dep.Path == "github.com/containers/gvisor-tap-vsock" {
			return C.CString(dep.Version)
		}
	}

	return C.CString("unknown")
}

func main() {
	// CGO library, no main needed
}
