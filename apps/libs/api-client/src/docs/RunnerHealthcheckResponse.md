# RunnerHealthcheckResponse


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**curatedImageRefs** | **Array&lt;string&gt;** | The OCI refs of the curated images this deployment currently serves (env-overridable). A runner consumes this once for its startup image prewarm — pulling the refs into its local cache before the first boxes arrive; a curated rotation reaches an already-running runner only after its next restart. Omitted (control planes predating the field) or empty means nothing to prewarm. | [optional] [default to undefined]

## Example

```typescript
import { RunnerHealthcheckResponse } from './api';

const instance: RunnerHealthcheckResponse = {
    curatedImageRefs,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
