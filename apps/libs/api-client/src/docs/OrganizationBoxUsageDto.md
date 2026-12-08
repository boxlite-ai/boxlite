# OrganizationBoxUsageDto


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**cpuHours** | **number** | vCPU-hours | [default to undefined]
**memoryGibHours** | **number** | GiB-hours | [default to undefined]
**diskGibHours** | **number** | GiB-hours | [default to undefined]
**costCents** | [**UsageCostDto**](UsageCostDto.md) |  | [default to undefined]
**boxId** | **string** |  | [default to undefined]

## Example

```typescript
import { OrganizationBoxUsageDto } from './api';

const instance: OrganizationBoxUsageDto = {
    cpuHours,
    memoryGibHours,
    diskGibHours,
    costCents,
    boxId,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
