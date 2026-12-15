# WebhookInitializationStatus


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**organizationId** | **string** | Organization ID | [default to undefined]
**svixApplicationId** | **string** | The ID of the Svix application | [default to undefined]
**lastError** | **string** | Compatibility field, always null | [default to undefined]
**retryCount** | **number** | Compatibility field, always zero | [default to undefined]
**createdAt** | **string** | When the Svix application was created | [default to undefined]
**updatedAt** | **string** | When the Svix application was last updated | [default to undefined]

## Example

```typescript
import { WebhookInitializationStatus } from './api';

const instance: WebhookInitializationStatus = {
    organizationId,
    svixApplicationId,
    lastError,
    retryCount,
    createdAt,
    updatedAt,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
