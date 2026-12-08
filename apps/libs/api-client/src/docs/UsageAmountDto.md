# UsageAmountDto


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**cpuHours** | **number** | vCPU-hours | [default to undefined]
**memoryGibHours** | **number** | GiB-hours | [default to undefined]
**diskGibHours** | **number** | GiB-hours | [default to undefined]
**costCents** | [**UsageCostDto**](UsageCostDto.md) |  | [default to undefined]

## Example

```typescript
import { UsageAmountDto } from './api';

const instance: UsageAmountDto = {
    cpuHours,
    memoryGibHours,
    diskGibHours,
    costCents,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
