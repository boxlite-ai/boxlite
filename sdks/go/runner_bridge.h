#ifndef BOXLITE_GO_RUNNER_BRIDGE_H
#define BOXLITE_GO_RUNNER_BRIDGE_H
#include "bridge.h"

/* Trusted Runner entries. cbindgen excludes these from boxlite.h, so the Go
 * Runner bridge (build tag boxlite_runner) is their only declarer. */

/* Platform network policy, from the Box's perspective. Field order must match
 * sdks/c/src/advanced_options.rs CNetworkPolicy; every field is 0 = unset. */
typedef struct CNetworkPolicy {
	uint64_t tx_kbps, rx_kbps, tx_burst_bytes, rx_burst_bytes;
	uint64_t tx_pps, rx_pps, max_active_connections, max_new_cps, cps_burst;
} CNetworkPolicy;

enum BoxliteErrorCode boxlite_internal_runner_start(CBoxHandle *, uint8_t, uint32_t, CBoxStartBoxCb, void *, CBoxliteError *);
enum BoxliteErrorCode boxlite_internal_runner_create(CBoxliteRuntime *, CBoxliteOptions *, const char *, const CNetworkPolicy *, CBoxCreateBoxCb, void *, CBoxliteError *);
enum BoxliteErrorCode boxlite_internal_runner_get_or_create(CBoxliteRuntime *, CBoxliteOptions *, const CNetworkPolicy *, CBoxGetOrCreateBoxCb, void *, CBoxliteError *);
enum BoxliteErrorCode boxlite_internal_runner_restore(CBoxliteRuntime *, const char *, const char *, const char *, const CNetworkPolicy *, CRuntimeImportCb, void *, CBoxliteError *);
bool boxlite_internal_runner_matches_restore(CBoxHandle *, const char *);
#endif
