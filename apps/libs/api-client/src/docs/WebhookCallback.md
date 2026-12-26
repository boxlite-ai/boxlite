# WebhookCallback


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**status** | **string** |  | [default to undefined]
**url** | **string** | Requested callback URL, or null when unavailable. | [default to undefined]
**appliedUrl** | **string** | Last confirmed URL while an update is pending or failed. | [optional] [default to undefined]
**lastErrorCode** | **string** |  | [optional] [default to undefined]
**revision** | **number** |  | [optional] [default to undefined]
**updatedAt** | **Date** |  | [optional] [default to undefined]

## Example

```typescript
import { WebhookCallback } from './api';

const instance: WebhookCallback = {
    status,
    url,
    appliedUrl,
    lastErrorCode,
    revision,
    updatedAt,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
