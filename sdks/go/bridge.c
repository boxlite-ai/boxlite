// Bridge between Go-exported callbacks and the typed C callback pointers
// expected by the BoxLite C API. Each accessor returns the callback as the
// strongly-typed function-pointer typedef so cgo wrappers in any Go file in
// this package can pass `C.cbXxx()` directly into the SDK.

#include "bridge.h"

// Forward declarations for the //export'd Go callbacks. The signatures must
// match the cbindgen-generated typedefs exactly; the casts in the accessor
// bodies validate that at compile time.
extern void goBoxliteOnStdout(uint8_t const *data, size_t len, void *ud);
extern void goBoxliteOnStderr(uint8_t const *data, size_t len, void *ud);
extern void goBoxliteOnExit(int exit_code, void *ud);
extern void goBoxliteOnBoxSyncExec(CSyncExecResult *res, CBoxliteError *err, void *ud);

extern void goBoxliteOnCreateBox(CBoxHandle *box, CBoxliteError *err, void *ud);
extern void goBoxliteOnBoxExport(char *archive_path, CBoxliteError *err, void *ud);
extern void goBoxliteOnRuntimeImport(CBoxHandle *box, CBoxliteError *err, void *ud);
extern void goBoxliteOnCheckpointInfo(CCheckpointInfo *info, CBoxliteError *err, void *ud);
extern void goBoxliteOnCheckpointList(CCheckpointList *list, CBoxliteError *err, void *ud);
extern void goBoxliteOnGetOrCreateBox(CBoxHandle *box, bool created, CBoxliteError *err, void *ud);
extern void goBoxliteOnGetBox(CBoxHandle *box, CBoxliteError *err, void *ud);
extern void goBoxliteOnStartBox(CBoxliteError *err, void *ud);
extern void goBoxliteOnStopBox(CBoxliteError *err, void *ud);
extern void goBoxliteOnRemoveBox(CBoxliteError *err, void *ud);
extern void goBoxliteOnCopy(CBoxliteError *err, void *ud);

extern void goBoxliteOnImagePull(CImagePullResult *res, CBoxliteError *err, void *ud);
extern void goBoxliteOnImageList(CImageInfoList *list, CBoxliteError *err, void *ud);
extern void goBoxliteOnImageGet(CImageDetail *detail, CBoxliteError *err, void *ud);
extern void goBoxliteOnImageRemove(CBoxliteError *err, void *ud);
extern void goBoxliteOnImageUsage(CImageUsage *usage, CBoxliteError *err, void *ud);

extern void goBoxliteOnVolume(CVolumeInfo *info, CBoxliteError *err, void *ud);
extern void goBoxliteOnVolumeList(CVolumeInfoList *list, CBoxliteError *err, void *ud);
extern void goBoxliteOnVolumeRemove(CBoxliteError *err, void *ud);

extern void goBoxliteOnRegistryCreate(CRegistryCredential *login, CBoxliteError *err, void *ud);
extern void goBoxliteOnRegistryList(CRegistryCredentialList *list, CBoxliteError *err, void *ud);
extern void goBoxliteOnRegistryRemove(CBoxliteError *err, void *ud);

extern void goBoxliteOnInfo(CBoxInfo *info, CBoxliteError *err, void *ud);
extern void goBoxliteOnInfoList(CBoxInfoList *list, CBoxliteError *err, void *ud);
extern void goBoxliteOnExecutionInfoList(CExecutionInfoList *list, CBoxliteError *err, void *ud);
extern void goBoxliteOnMount(char *json, CBoxliteError *err, void *ud);

extern void goBoxliteOnBoxMetrics(CBoxMetrics *m, CBoxliteError *err, void *ud);
extern void goBoxliteOnBoxMetricsV2(CBoxMetricsV2 *m, CBoxliteError *err, void *ud);
extern void goBoxliteOnRuntimeMetrics(CRuntimeMetrics *m, CBoxliteError *err, void *ud);

extern void goBoxliteOnRuntimeShutdown(CBoxliteError *err, void *ud);

extern void goBoxliteOnExecutionWait(int exit_code, CBoxliteError *err, void *ud);
extern void goBoxliteOnExecutionKill(CBoxliteError *err, void *ud);
extern void goBoxliteOnExecutionSignal(CBoxliteError *err, void *ud);
extern void goBoxliteOnExecutionResize(CBoxliteError *err, void *ud);
extern void goBoxliteOnTunnelForwarderWait(CBoxliteError *err, void *ud);
extern void goBoxliteOnTunnelForwarderClose(CBoxliteError *err, void *ud);

extern void goBoxliteOnSSHStatus(CSshStatus *status, CBoxliteError *err, void *ud);

CBoxStdoutCb cbStdout(void) { return (CBoxStdoutCb)goBoxliteOnStdout; }
CBoxStderrCb cbStderr(void) { return (CBoxStderrCb)goBoxliteOnStderr; }
CBoxExitCb cbExit(void) { return (CBoxExitCb)goBoxliteOnExit; }
CBoxSyncExecCb cbBoxSyncExec(void) { return (CBoxSyncExecCb)goBoxliteOnBoxSyncExec; }

CBoxCreateBoxCb cbCreateBox(void) { return (CBoxCreateBoxCb)goBoxliteOnCreateBox; }
CBoxExportCb cbBoxExport(void) {
    return (CBoxExportCb)goBoxliteOnBoxExport;
}
CRuntimeImportCb cbRuntimeImport(void) {
    return (CRuntimeImportCb)goBoxliteOnRuntimeImport;
}

CCheckpointInfoCb cbCheckpointInfo(void) { return (CCheckpointInfoCb)goBoxliteOnCheckpointInfo; }
CCheckpointListCb cbCheckpointList(void) { return (CCheckpointListCb)goBoxliteOnCheckpointList; }
CBoxGetOrCreateBoxCb cbGetOrCreateBox(void) { return (CBoxGetOrCreateBoxCb)goBoxliteOnGetOrCreateBox; }
CBoxGetBoxCb cbGetBox(void) { return (CBoxGetBoxCb)goBoxliteOnGetBox; }
CBoxStartBoxCb cbStartBox(void) { return (CBoxStartBoxCb)goBoxliteOnStartBox; }
CBoxStopBoxCb cbStopBox(void) { return (CBoxStopBoxCb)goBoxliteOnStopBox; }
CBoxRemoveBoxCb cbRemoveBox(void) { return (CBoxRemoveBoxCb)goBoxliteOnRemoveBox; }
CBoxCopyCb cbCopy(void) { return (CBoxCopyCb)goBoxliteOnCopy; }

CBoxImagePullCb cbImagePull(void) { return (CBoxImagePullCb)goBoxliteOnImagePull; }
CBoxImageListCb cbImageList(void) { return (CBoxImageListCb)goBoxliteOnImageList; }
CBoxImageGetCb cbImageGet(void) { return (CBoxImageGetCb)goBoxliteOnImageGet; }
CBoxImageRemoveCb cbImageRemove(void) { return (CBoxImageRemoveCb)goBoxliteOnImageRemove; }
CBoxImageUsageCb cbImageUsage(void) { return (CBoxImageUsageCb)goBoxliteOnImageUsage; }

// Create and Get both deliver a single CVolumeInfo, so they share the
// goBoxliteOnVolume trampoline (cast to their distinct typedef).
CBoxVolumeCreateCb cbVolumeCreate(void) { return (CBoxVolumeCreateCb)goBoxliteOnVolume; }
CBoxVolumeGetCb cbVolumeGet(void) { return (CBoxVolumeGetCb)goBoxliteOnVolume; }
CBoxVolumeListCb cbVolumeList(void) { return (CBoxVolumeListCb)goBoxliteOnVolumeList; }
CBoxVolumeRemoveCb cbVolumeRemove(void) { return (CBoxVolumeRemoveCb)goBoxliteOnVolumeRemove; }

CBoxRegistryCreateCb cbRegistryCreate(void) { return (CBoxRegistryCreateCb)goBoxliteOnRegistryCreate; }
CBoxRegistryListCb cbRegistryList(void) { return (CBoxRegistryListCb)goBoxliteOnRegistryList; }
CBoxRegistryRemoveCb cbRegistryRemove(void) { return (CBoxRegistryRemoveCb)goBoxliteOnRegistryRemove; }

CBoxInfoCb cbInfo(void) { return (CBoxInfoCb)goBoxliteOnInfo; }
CBoxInfoListCb cbInfoList(void) { return (CBoxInfoListCb)goBoxliteOnInfoList; }
CExecutionInfoListCb cbExecutionInfoList(void) { return (CExecutionInfoListCb)goBoxliteOnExecutionInfoList; }
static void onMount(const char *json, const CBoxliteError *err, void *ud) {
    goBoxliteOnMount((char *)json, (CBoxliteError *)err, ud);
}
CBoxMountCb cbMount(void) { return onMount; }

CBoxMetricsCb cbBoxMetrics(void) { return (CBoxMetricsCb)goBoxliteOnBoxMetrics; }
CBoxMetricsV2Cb cbBoxMetricsV2(void) { return (CBoxMetricsV2Cb)goBoxliteOnBoxMetricsV2; }
CRuntimeMetricsCb cbRuntimeMetrics(void) { return (CRuntimeMetricsCb)goBoxliteOnRuntimeMetrics; }

CRuntimeShutdownCb cbRuntimeShutdown(void) { return (CRuntimeShutdownCb)goBoxliteOnRuntimeShutdown; }

CExecutionWaitCb cbExecutionWait(void) { return (CExecutionWaitCb)goBoxliteOnExecutionWait; }
CExecutionKillCb cbExecutionKill(void) { return (CExecutionKillCb)goBoxliteOnExecutionKill; }
CExecutionSignalCb cbExecutionSignal(void) { return (CExecutionSignalCb)goBoxliteOnExecutionSignal; }
CExecutionResizeCb cbExecutionResize(void) { return (CExecutionResizeCb)goBoxliteOnExecutionResize; }
CTunnelForwarderWaitCb cbTunnelForwarderWait(void) { return (CTunnelForwarderWaitCb)goBoxliteOnTunnelForwarderWait; }
CTunnelForwarderCloseCb cbTunnelForwarderClose(void) { return (CTunnelForwarderCloseCb)goBoxliteOnTunnelForwarderClose; }

// All SSH operations deliver one CSshStatus, so they share the
// goBoxliteOnSSHStatus trampoline (cast to their distinct typedef).
CBoxSshConfigureCb cbSSHConfigure(void) { return (CBoxSshConfigureCb)goBoxliteOnSSHStatus; }
CBoxSshStatusCb cbSSHStatus(void) { return (CBoxSshStatusCb)goBoxliteOnSSHStatus; }
CBoxSshDisableCb cbSSHDisable(void) { return (CBoxSshDisableCb)goBoxliteOnSSHStatus; }
CBoxSshEnableCb cbSSHEnable(void) { return (CBoxSshEnableCb)goBoxliteOnSSHStatus; }
