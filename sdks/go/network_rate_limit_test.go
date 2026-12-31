package boxlite

import "testing"

func TestAdvancedOptionsSetNetworkRateLimit(t *testing.T) {
	advanced, err := NewAdvancedBoxOptions()
	if err != nil {
		t.Fatalf("NewAdvancedBoxOptions: %v", err)
	}
	defer advanced.Close()

	for _, limit := range []NetworkRateLimit{
		{TxKbps: 20_000, RxKbps: 200_000},
		{TxKbps: 1_000},
		{},
	} {
		if err := advanced.SetNetworkRateLimit(limit); err != nil {
			t.Fatalf("SetNetworkRateLimit(%+v): %v", limit, err)
		}
	}

	// A cap the bridge cannot represent is refused without replacing the
	// previous caps, which the create then still carries.
	if err := advanced.SetNetworkRateLimit(NetworkRateLimit{TxKbps: 20_000}); err != nil {
		t.Fatalf("SetNetworkRateLimit: %v", err)
	}
	err = advanced.SetNetworkRateLimit(NetworkRateLimit{TxKbps: ^uint64(0)})
	if !IsInvalidArgument(err) {
		t.Fatalf("SetNetworkRateLimit(max) = %v, want ErrInvalidArgument", err)
	}

	cfg := &boxConfig{}
	WithAdvancedOptions(advanced)(cfg)
	if err := buildAndFreeCOptions("alpine:latest", cfg); err != nil {
		t.Fatalf("buildAndFreeCOptions with caps: %v", err)
	}
}
