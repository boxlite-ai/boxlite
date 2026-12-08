# OrganizationUsageDto


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**from** | **Date** |  | [default to undefined]
**to** | **Date** |  | [default to undefined]
**granularity** | **string** |  | [default to undefined]
**total** | [**UsageAmountDto**](UsageAmountDto.md) |  | [default to undefined]
**boxes** | [**Array&lt;OrganizationBoxUsageDto&gt;**](OrganizationBoxUsageDto.md) | Boxes with archived usage in the range. | [default to undefined]
**buckets** | [**Array&lt;OrganizationUsageBucketDto&gt;**](OrganizationUsageBucketDto.md) |  | [default to undefined]

## Example

```typescript
import { OrganizationUsageDto } from './api';

const instance: OrganizationUsageDto = {
    from,
    to,
    granularity,
    total,
    boxes,
    buckets,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
