# RunnerHealthcheck


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**nestedVirtualizationEnabled** | **boolean** | Runner runtime authorizes nested virtualization | [optional] [default to undefined]
**supportsPrivileged** | **boolean** | Runner preserves the guest privileged creation option | [optional] [default to undefined]
**capabilities** | **Array&lt;string&gt;** | Capabilities the runner binary supports (e.g. \&quot;filestore\&quot;). Absent from runners predating capability reporting, which the API treats as supporting none of them | [optional] [default to undefined]
**cpuModel** | **string** | Host CPU model reported by the runner for full-checkpoint compatibility visibility | [optional] [default to undefined]
**cpuFingerprint** | **string** | Normalized CPU feature fingerprint reported by the runner. Full checkpoints record this value and only restore onto runners reporting the same fingerprint. | [optional] [default to undefined]
**metrics** | [**RunnerHealthMetrics**](RunnerHealthMetrics.md) | Runner metrics | [optional] [default to undefined]
**serviceHealth** | [**Array&lt;RunnerServiceHealth&gt;**](RunnerServiceHealth.md) | Health status of individual services on the runner | [optional] [default to undefined]
**dataDiskRef** | [**RunnerDataDiskRef**](RunnerDataDiskRef.md) | Cloud identity of the runner data disk. The runner reports it only while its own check confirms the device carries the BoxLite home, and omitting it clears any stored identity. | [optional] [default to undefined]
**domain** | **string** | Runner domain | [optional] [default to undefined]
**proxyUrl** | **string** | Runner proxy URL | [optional] [default to undefined]
**apiUrl** | **string** | Runner API URL | [optional] [default to undefined]
**appVersion** | **string** | Runner app version | [default to undefined]

## Example

```typescript
import { RunnerHealthcheck } from './api';

const instance: RunnerHealthcheck = {
    nestedVirtualizationEnabled,
    supportsPrivileged,
    capabilities,
    cpuModel,
    cpuFingerprint,
    metrics,
    serviceHealth,
    dataDiskRef,
    domain,
    proxyUrl,
    apiUrl,
    appVersion,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
