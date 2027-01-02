package boxlite

/*
#include "bridge.h"
*/
import "C"
import (
	"context"
	"runtime/cgo"
	"strings"
	"time"
	"unsafe"
)

// State represents the lifecycle state of a box.
type State string

// The full set the runtime can report, 1:1 with the core's BoxStatus
// (src/boxlite/src/litebox/state.rs) as the FFI layer spells it
// (sdks/c/src/info.rs). Unknown, Paused and Failed were previously unnameable
// from Go, so callers switching on State silently funnelled them into their
// default branch.
const (
	StateUnknown    State = "unknown"
	StateConfigured State = "configured"
	StateRunning    State = "running"
	StateStopping   State = "stopping"
	StateStopped    State = "stopped"
	StatePaused     State = "paused"
	StateFailed     State = "failed"
)

// PublishedPort is a concrete host publication for a guest service port.
type PublishedPort struct {
	GuestPort int
	HostIP    string
	HostPort  int
	Protocol  PortProtocol
}

// OutboundNetworkInfo is the network configuration for outbound
// (guest → internet) traffic.
type OutboundNetworkInfo struct {
	Mode     NetworkMode
	AllowNet []string
	DenyNet  []string
}

// InboundNetworkInfo is the network configuration for inbound
// (internet → guest) traffic.
type InboundNetworkInfo struct {
	Mode     NetworkMode
	AllowNet []string
}

// NetworkInfo describes the box network and its resolved local publications.
type NetworkInfo struct {
	Outbound OutboundNetworkInfo
	Inbound  InboundNetworkInfo

	// Mode mirrors Outbound.Mode for pre-split readers.
	//
	// Deprecated: read Outbound.Mode.
	Mode NetworkMode

	// AllowNet mirrors Outbound.AllowNet for pre-split readers.
	//
	// Deprecated: read Outbound.AllowNet.
	AllowNet []string
	// PublishedPorts is nil when this handle does not know the bindings. A
	// non-nil empty slice means that the box has no active publications.
	PublishedPorts []PublishedPort
}

// BoxInfo holds information about a box.
type BoxInfo struct {
	ID         string
	Name       string
	Image      string
	State      State
	Running    bool
	PID        int
	CPUs       float64
	MemoryMiB  int
	DiskSizeGB uint64
	Network    *NetworkInfo
	AutoStop   uint32
	AutoDelete uint32
	AutoResume bool
	CreatedAt  time.Time
	// StartedAt is when the box most recently entered Running; the zero time
	// means no such start time has been recorded. It is preserved after stop or
	// reboot and describes PID whenever PID is nonzero. It does not report when
	// the configured user task becomes ready, exits, or completes; those are
	// workload lifecycle outcomes.
	StartedAt time.Time
	// LastActivityAt is when the box was last active, as recorded by the
	// control plane from execution, file and proxy traffic — the clock AutoStop
	// measures idleness against. The zero time means no activity was
	// recorded, which is always the case for local runtimes.
	LastActivityAt time.Time
	// ExitCode is how the box's main command ended, set once the runtime
	// recorded it and nil otherwise. Stopping a box signals that command, so
	// this also carries what the stop produced. It is a pointer, not a plain
	// int, because 0 is the exit code of every command that succeeded and so
	// cannot double as "no exit code recorded".
	ExitCode *int
	// ResolvedImage is what Image resolved to when this box's disk was built —
	// the build the box actually runs, where Image is the reference as given.
	// Nil for a box booted from a local rootfs path, for one imported from an
	// archive, for one whose disk predates the record, and from a backend that
	// does not know it.
	ResolvedImage *ResolvedImage
	// Vmm is the persisted VMM backend for this box (VmmLibkrun or
	// VmmNative), or empty when unknown (for example from an older REST
	// server that does not report it).
	Vmm Vmm
}

// ResolvedImage names an image build the way its registry does.
type ResolvedImage struct {
	// ManifestDigest is the registry's digest for the build.
	ManifestDigest string
	// TotalLayerSize is the declared on-registry size of its layers, in bytes.
	TotalLayerSize int64
}

// Info returns information about the box.
func (b *Box) Info(ctx context.Context) (*BoxInfo, error) {
	details, err := b.Details(ctx, false)
	if err != nil {
		return nil, err
	}
	return details.Info, nil
}

// BoxDetails carries binding evidence when available from the same lookup.
type BoxDetails struct {
	Info    *BoxInfo
	Binding *ManagedProxyStatus
}

// Details checks Cloud support first when verifyProxy is true.
func (b *Box) Details(ctx context.Context, verifyProxy bool) (*BoxDetails, error) {
	handle, unlock, err := b.acquire()
	if err != nil {
		return nil, err
	}

	b.runtime.ensureDrainRunning()

	ch := make(chan infoResult, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	var code C.enum_BoxliteErrorCode
	if verifyProxy {
		code = C.boxlite_internal_go_box_details(handle, C.cbInfo(), handleToPtr(h), &cerr)
	} else {
		code = C.boxlite_box_info(handle, C.cbInfo(), handleToPtr(h), &cerr)
	}
	unlock()
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return nil, freeError(&cerr)
	}

	select {
	case res := <-ch:
		if res.value != nil && res.value.Name != "" {
			b.mu.Lock()
			if b.name == "" {
				b.name = res.value.Name
			}
			b.mu.Unlock()
		}
		if res.err != nil {
			return nil, res.err
		}
		return &BoxDetails{Info: res.value, Binding: res.binding}, nil
	case <-ctx.Done():
		drainAndDelete(ch, h, b.runtime.closing)
		return nil, ctx.Err()
	case <-b.runtime.closing:
		drainAndDelete(ch, h, b.runtime.closing)
		return nil, ErrRuntimeClosed
	}
}

// ListInfo lists all boxes.
func (r *Runtime) ListInfo(ctx context.Context) ([]BoxInfo, error) {
	r.ensureDrainRunning()

	ch := make(chan infoListResult, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	code := C.boxlite_list_info(r.handle, C.cbInfoList(), handleToPtr(h), &cerr)
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return nil, freeError(&cerr)
	}

	select {
	case res := <-ch:
		return res.value, res.err
	case <-ctx.Done():
		drainAndDelete(ch, h, r.closing)
		return nil, ctx.Err()
	case <-r.closing:
		drainAndDelete(ch, h, r.closing)
		return nil, ErrRuntimeClosed
	}
}

// GetInfo retrieves info for a box by ID or name without attaching a handle.
func (r *Runtime) GetInfo(ctx context.Context, idOrName string) (*BoxInfo, error) {
	d, err := r.GetDetails(ctx, idOrName, false)
	if err != nil {
		return nil, err
	}
	return d.Info, nil
}

// GetDetails reads metadata and optional proxy evidence without a second Box request.
func (r *Runtime) GetDetails(ctx context.Context, idOrName string, verifyProxy bool) (*BoxDetails, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if strings.IndexByte(idOrName, 0) >= 0 {
		return nil, &Error{Code: ErrInvalidArgument, Message: "Box ID or name cannot contain NUL"}
	}
	// Native submission takes ownership of its own runtime reference.
	// Keep the handle alive through that call, never across callback delivery.
	r.agentMu.RLock()
	if r.agentClosed || r.handle == nil {
		r.agentMu.RUnlock()
		return nil, ErrRuntimeClosed
	}
	r.ensureDrainRunning()

	cID := toCString(idOrName)
	defer C.free(unsafe.Pointer(cID))

	ch := make(chan infoResult, 1)
	h := registerHandleForDispatch(cgo.NewHandle(ch))

	var cerr C.CBoxliteError
	var code C.enum_BoxliteErrorCode
	if verifyProxy {
		code = C.boxlite_internal_go_get_details(r.handle, cID, C.cbInfo(), handleToPtr(h), &cerr)
	} else {
		code = C.boxlite_get_info(r.handle, cID, C.cbInfo(), handleToPtr(h), &cerr)
	}
	r.agentMu.RUnlock()
	if code != C.Ok {
		deleteHandleForDispatch(h)
		return nil, freeError(&cerr)
	}

	select {
	case res := <-ch:
		if res.err != nil {
			return nil, res.err
		}
		return &BoxDetails{Info: res.value, Binding: res.binding}, nil
	case <-ctx.Done():
		drainAndDelete(ch, h, r.closing)
		return nil, ctx.Err()
	case <-r.closing:
		drainAndDelete(ch, h, r.closing)
		return nil, ErrRuntimeClosed
	}
}

func cBoxInfoToGo(info *C.CBoxInfo) BoxInfo {
	pid := int(info.pid)
	var boxStartedAt time.Time
	if ms := int64(info.started_at); ms > 0 {
		boxStartedAt = time.UnixMilli(ms)
	}
	var boxLastActivityAt time.Time
	if ms := int64(info.last_activity_at); ms > 0 {
		boxLastActivityAt = time.UnixMilli(ms)
	}
	// Null is the absence, so `0` needs no special handling here: the C side
	// allocates only when the runtime recorded a code. Testing the value
	// instead would drop every clean exit.
	var boxExitCode *int
	if info.exit_code != nil {
		code := int(*info.exit_code)
		boxExitCode = &code
	}
	return BoxInfo{
		ID:         cString(info.id),
		Name:       cString(info.name),
		Image:      cString(info.image),
		State:      State(cString(info.status)),
		Running:    info.running != 0,
		PID:        pid,
		CPUs:       float64(info.cpus),
		MemoryMiB:  int(info.memory_mib),
		DiskSizeGB: uint64(info.disk_size_gb),
		Network:    cNetworkInfoToGo(info.network),
		AutoStop:   uint32(info.auto_stop),
		AutoDelete: uint32(info.auto_delete),
		AutoResume: info.auto_resume != 0,
		CreatedAt:  time.Unix(int64(info.created_at), 0),

		StartedAt:      boxStartedAt,
		LastActivityAt: boxLastActivityAt,
		ExitCode:       boxExitCode,
		ResolvedImage:  cResolvedImageToGo(info),
		Vmm:            Vmm(cString(info.vmm)),
	}
}

// cResolvedImageToGo reads the resolved image off a native BoxInfo; a null
// digest means it is not known.
func cResolvedImageToGo(info *C.CBoxInfo) *ResolvedImage {
	if info.resolved_image_digest == nil {
		return nil
	}
	return &ResolvedImage{
		ManifestDigest: cString(info.resolved_image_digest),
		TotalLayerSize: int64(info.resolved_image_size),
	}
}

func networkModeFromCValue(mode uint32) NetworkMode {
	switch mode {
	case uint32(C.BoxliteNetworkModeEnabled):
		return NetworkModeEnabled
	case uint32(C.BoxliteNetworkModeDisabled):
		return NetworkModeDisabled
	default:
		return NetworkMode("")
	}
}

func portProtocolFromCValue(protocol uint32) PortProtocol {
	switch protocol {
	case uint32(C.BoxlitePortProtocolTcp):
		return PortProtocolTcp
	case uint32(C.BoxlitePortProtocolUdp):
		return PortProtocolUdp
	default:
		return PortProtocolUnknown
	}
}

// cOutboundNetworkInfoToGo converts a C outbound network struct to Go.
func cOutboundNetworkInfoToGo(direction C.COutboundNetworkInfo) OutboundNetworkInfo {
	allowNet := make([]string, 0, int(direction.allow_net_count))
	if direction.allow_net != nil && direction.allow_net_count > 0 {
		for _, host := range unsafe.Slice(direction.allow_net, int(direction.allow_net_count)) {
			allowNet = append(allowNet, cString(host))
		}
	}
	return OutboundNetworkInfo{
		Mode:     networkModeFromCValue(direction.mode),
		AllowNet: allowNet,
	}
}

// cInboundNetworkInfoToGo converts a C inbound network struct to Go.
func cInboundNetworkInfoToGo(direction C.CInboundNetworkInfo) InboundNetworkInfo {
	allowNet := make([]string, 0, int(direction.allow_net_count))
	if direction.allow_net != nil && direction.allow_net_count > 0 {
		for _, host := range unsafe.Slice(direction.allow_net, int(direction.allow_net_count)) {
			allowNet = append(allowNet, cString(host))
		}
	}
	return InboundNetworkInfo{
		Mode:     networkModeFromCValue(direction.mode),
		AllowNet: allowNet,
	}
}

func cNetworkInfoToGo(network *C.CNetworkInfo) *NetworkInfo {
	if network == nil {
		return nil
	}

	var publishedPorts []PublishedPort
	if network.published_ports != nil {
		ports := network.published_ports
		publishedPorts = make([]PublishedPort, 0, int(ports.count))
		if ports.items != nil && ports.count > 0 {
			for _, port := range unsafe.Slice(ports.items, int(ports.count)) {
				publishedPorts = append(publishedPorts, PublishedPort{
					GuestPort: int(port.guest_port),
					HostIP:    cString(port.host_ip),
					HostPort:  int(port.host_port),
					Protocol:  portProtocolFromCValue(port.protocol),
				})
			}
		}
	}

	outbound := cOutboundNetworkInfoToGo(network.outbound)
	if network.deny_net != nil {
		outbound.DenyNet = make([]string, 0, int(network.deny_net_count))
		for _, host := range unsafe.Slice(network.deny_net, int(network.deny_net_count)) {
			outbound.DenyNet = append(outbound.DenyNet, cString(host))
		}
	}
	return &NetworkInfo{
		Outbound:       outbound,
		Inbound:        cInboundNetworkInfoToGo(network.inbound),
		Mode:           outbound.Mode,
		AllowNet:       outbound.AllowNet,
		PublishedPorts: publishedPorts,
	}
}

// convertBoxInfoList materialises a CBoxInfoList* into Go BoxInfo slice.
// The caller is responsible for freeing the C list afterwards.
func convertBoxInfoList(list *C.CBoxInfoList) []BoxInfo {
	if list == nil || list.count == 0 || list.items == nil {
		return nil
	}
	items := unsafe.Slice(list.items, int(list.count))
	out := make([]BoxInfo, len(items))
	for i := range items {
		out[i] = cBoxInfoToGo(&items[i])
	}
	return out
}
