// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

package controllers

import (
	"encoding/json"
	"errors"
	"net/http"
	"strings"
	"testing"
)

func TestBoxliteUploadRejectsPartiallyDecodedQuery(t *testing.T) {
	// ParseQuery can return a valid path alongside an error in another field.
	for _, query := range []string{"path=%ZZ", "path=/tmp/file&overwrite=%", "path=/tmp/file&other=a;b"} {
		w := runHandler(http.MethodPut, "/v1/boxes/:boxId/files", "/v1/boxes/box/files?"+query, nil, BoxliteFileUpload)
		want := `{"error":{"message":"invalid query encoding","type":"InvalidArgumentError","code":"invalid_argument"}}`
		if w.Code != http.StatusBadRequest || !jsonEqual(t, w.Body.String(), want) {
			t.Errorf("%s: %d %s", query, w.Code, w.Body)
		}
	}
}

func TestBoxliteSSHRejectsNonStringFields(t *testing.T) {
	for name, body := range map[string]string{
		"private key": strings.Replace(sshBody("", ""), `"`+sshSecret+`"`, `["`+sshSecret+`"]`, 1),
		"login":       strings.Replace(sshBody("", ""), `"alice"`, `null`, 1),
		"public key":  sshBody("", `,"ca":{"public_key":null,"principal":"ops"}`),
		"principal":   sshBody("", `,"ca":{"public_key":"key","principal":42}`),
	} {
		w := runHandler(http.MethodPost, "/v1/boxes/:boxId/ssh", "/v1/boxes/box/ssh", strings.NewReader(body), BoxliteSSHConfigure)
		want := `{"error":{"message":"invalid SSH configuration","type":"InvalidArgumentError","code":"invalid_argument"}}`
		if w.Code != http.StatusBadRequest || !jsonEqual(t, w.Body.String(), want) {
			t.Errorf("%s: %d %s", name, w.Code, w.Body)
		}
	}
}

func TestBoxliteSSHMalformedMemberErrorsAreRedacted(t *testing.T) {
	for _, raw := range []string{`{"` + sshSecret, `{"host_private_key":"` + sshSecret} {
		members, err := jsonMembers(json.RawMessage(raw), []string{"host_private_key"})
		if members != nil || !errors.Is(err, errInvalidSSHConfig) {
			t.Errorf("malformed SSH member: members=%v err=%v", members, err)
		}
	}
}

func TestBoxliteNetworkPolicyRejectsOversizeTrailingWhitespace(t *testing.T) {
	body := `{"mode":"enabled"}`
	body += strings.Repeat(" ", (64<<10)+1-len(body))
	w := runHandler(http.MethodPut, "/v1/boxes/:boxId/network/outbound", "/v1/boxes/box/network/outbound", strings.NewReader(body), BoxliteSetOutboundNetwork)
	assertErrorEnvelope(t, w, http.StatusBadRequest, "InvalidArgumentError", "invalid_argument")
}
