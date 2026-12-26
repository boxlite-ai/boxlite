# UpdateJobStatus


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**status** | [**JobStatus**](JobStatus.md) | The new status of the job | [default to undefined]
**errorMessage** | **string** | Error message if the job failed | [optional] [default to undefined]
**resultMetadata** | **string** | Result metadata for the job | [optional] [default to undefined]
**reportedImage** | **{ [key: string]: any; }** | Image the runner resolved while creating this box. The control plane pins that build for the reporting runner, so later creations of the same reference skip the registry manifest check. Omitted by runners that do not report it and by failed creates. | [optional] [default to undefined]

## Example

```typescript
import { UpdateJobStatus } from './api';

const instance: UpdateJobStatus = {
    status,
    errorMessage,
    resultMetadata,
    reportedImage,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
