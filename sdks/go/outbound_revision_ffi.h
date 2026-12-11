#ifndef BOXLITE_GO_OUTBOUND_REVISION_FFI_H
#define BOXLITE_GO_OUTBOUND_REVISION_FFI_H

#include "boxlite.h"

// The C SDK build checks these prototypes against the Rust FFI definitions.
enum BoxliteErrorCode boxlite_network_outbound_snapshot(
    CBoxNetworkHandle *network, char **out_json, CBoxliteError *out_error);
enum BoxliteErrorCode boxlite_network_outbound_status(
    CBoxNetworkHandle *network, char **out_json, CBoxliteError *out_error);
enum BoxliteErrorCode boxlite_network_outbound_recovery_status(
    CBoxNetworkHandle *network, char **out_json, CBoxliteError *out_error);
enum BoxliteErrorCode boxlite_network_replace_outbound_snapshot(
    CBoxNetworkHandle *network, const char *expected_revision,
    const char *candidate_revision, const char *policy_json, uint8_t *out_applied,
    CBoxliteError *out_error);
enum BoxliteErrorCode boxlite_network_recover_outbound_snapshot(
    CBoxNetworkHandle *network, const char *boot_id,
    const char *expected_revision, const char *candidate_revision,
    const char *policy_json, uint8_t *out_applied, CBoxliteError *out_error);

#endif
