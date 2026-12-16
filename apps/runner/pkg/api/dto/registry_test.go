// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

package dto

import "testing"

func TestRegistryAuthRequiresBothFields(t *testing.T) {
	user, password, empty := "user", "secret", ""
	for _, tc := range []struct {
		user, password *string
		want           bool
	}{
		{nil, nil, false}, {nil, &password, false}, {&user, nil, false},
		{&empty, &password, false}, {&user, &empty, false}, {&user, &password, true},
	} {
		r := RegistryDTO{Username: tc.user, Password: tc.password}
		if got := r.HasAuth(); got != tc.want {
			t.Errorf("HasAuth = %t, want %t", got, tc.want)
		}
	}
}
