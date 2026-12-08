# OrganizationUsageBucketDto


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**cpuHours** | **number** | vCPU-hours | [default to undefined]
**memoryGibHours** | **number** | GiB-hours | [default to undefined]
**diskGibHours** | **number** | GiB-hours | [default to undefined]
**costCents** | [**UsageCostDto**](UsageCostDto.md) |  | [default to undefined]
**from** | **Date** |  | [default to undefined]
**to** | **Date** |  | [default to undefined]

## Example

```typescript
import { OrganizationUsageBucketDto } from './api';

const instance: OrganizationUsageBucketDto = {
    cpuHours,
    memoryGibHours,
    diskGibHours,
    costCents,
    from,
    to,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
