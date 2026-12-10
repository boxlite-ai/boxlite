# OrganizationUsageDto


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**from** | **Date** |  | [default to undefined]
**to** | **Date** |  | [default to undefined]
**page** | **number** |  | [default to undefined]
**pageSize** | **number** |  | [default to undefined]
**total** | [**OrganizationUsageTotalDto**](OrganizationUsageTotalDto.md) |  | [default to undefined]
**items** | [**Array&lt;OrganizationBoxUsageDto&gt;**](OrganizationBoxUsageDto.md) | Page of Boxes with archived usage in the range. | [default to undefined]

## Example

```typescript
import { OrganizationUsageDto } from './api';

const instance: OrganizationUsageDto = {
    from,
    to,
    page,
    pageSize,
    total,
    items,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
