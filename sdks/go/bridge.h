// Bridge accessor declarations for the Go-exported callback symbols.
// Implementation lives in bridge.c; consumers include this header in their
// cgo preamble to call C.cbXxx() from Go.

#ifndef BOXLITE_GO_BRIDGE_H
#define BOXLITE_GO_BRIDGE_H

#include "boxlite.h"

extern enum BoxliteErrorCode boxlite_internal_go_remove_created(CBoxliteRuntime*, CBoxHandle*, CBoxRemoveBoxCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_go_box_details(CBoxHandle*, CBoxInfoCb, void*, CBoxliteError*);
extern enum BoxliteErrorCode boxlite_internal_go_get_details(CBoxliteRuntime*,const char*, CBoxInfoCb,void*,CBoxliteError*);

extern CBoxStdoutCb cbStdout(void);
extern CBoxStderrCb cbStderr(void);
extern CBoxExitCb cbExit(void);
extern CBoxSyncExecCb cbBoxSyncExec(void);

extern CBoxCreateBoxCb cbCreateBox(void);
extern CBoxExportCb cbBoxExport(void);
extern CRuntimeImportCb cbRuntimeImport(void);
extern CCheckpointInfoCb cbCheckpointInfo(void);
extern CCheckpointListCb cbCheckpointList(void);
extern CBoxGetOrCreateBoxCb cbGetOrCreateBox(void);
extern CBoxGetBoxCb cbGetBox(void);
extern CBoxStartBoxCb cbStartBox(void);
extern CBoxStopBoxCb cbStopBox(void);
extern CBoxRemoveBoxCb cbRemoveBox(void);
extern CBoxCopyCb cbCopy(void);

extern CBoxImagePullCb cbImagePull(void);
extern CBoxImageListCb cbImageList(void);
extern CBoxImageGetCb cbImageGet(void);
extern CBoxImageRemoveCb cbImageRemove(void);
extern CBoxImageUsageCb cbImageUsage(void);

extern CBoxVolumeCreateCb cbVolumeCreate(void);
extern CBoxVolumeListCb cbVolumeList(void);
extern CBoxVolumeGetCb cbVolumeGet(void);
extern CBoxVolumeRemoveCb cbVolumeRemove(void);

extern CBoxRegistryCreateCb cbRegistryCreate(void);
extern CBoxRegistryListCb cbRegistryList(void);
extern CBoxRegistryRemoveCb cbRegistryRemove(void);

extern CBoxInfoCb cbInfo(void);
extern CBoxInfoListCb cbInfoList(void);
extern CExecutionInfoListCb cbExecutionInfoList(void);
extern CBoxMountCb cbMount(void);
extern CBoxResizeCb cbResize(void);

extern CBoxMetricsCb cbBoxMetrics(void);
extern CRuntimeMetricsCb cbRuntimeMetrics(void);

extern CRuntimeShutdownCb cbRuntimeShutdown(void);

extern CExecutionWaitCb cbExecutionWait(void);
extern CExecutionKillCb cbExecutionKill(void);
extern CExecutionSignalCb cbExecutionSignal(void);
extern CExecutionResizeCb cbExecutionResize(void);
extern CTunnelForwarderWaitCb cbTunnelForwarderWait(void);
extern CTunnelForwarderCloseCb cbTunnelForwarderClose(void);

extern CBoxSshConfigureCb cbSSHConfigure(void);
extern CBoxSshStatusCb cbSSHStatus(void);
extern CBoxSshDisableCb cbSSHDisable(void);
extern CBoxSshEnableCb cbSSHEnable(void);

#endif // BOXLITE_GO_BRIDGE_H
