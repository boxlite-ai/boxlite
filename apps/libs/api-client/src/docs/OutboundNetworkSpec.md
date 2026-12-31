# OutboundNetworkSpec


## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**proxy** | **string** | Name of the bound organization proxy | [optional] [default to undefined]
**udp** | **string** |  | [optional] [default to undefined]
**mode** | [**NetworkMode**](NetworkMode.md) | Whether the guest may reach out | [default to undefined]
**allow_net** | **Array&lt;string&gt;** | Allowed destinations. An empty list still honors exclusions. | [default to undefined]
**deny_net** | **Array&lt;string&gt;** | Denied destinations take precedence over allowed ones. | [optional] [default to undefined]

## Example

```typescript
import { OutboundNetworkSpec } from './api';

const instance: OutboundNetworkSpec = {
    proxy,
    udp,
    mode,
    allow_net,
    deny_net,
};
```

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)
