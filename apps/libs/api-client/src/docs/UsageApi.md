# UsageApi

All URIs are relative to *http://localhost:3000*

|Method | HTTP request | Description|
|------------- | ------------- | -------------|
|[**getOrganizationBoxUsage**](#getorganizationboxusage) | **GET** /organizations/{organizationId}/usage/boxes | Get organization archived resource usage per Box|
|[**getOrganizationUsageConcurrency**](#getorganizationusageconcurrency) | **GET** /organizations/{organizationId}/concurrency | Get organization concurrency timeline|

# **getOrganizationBoxUsage**
> OrganizationUsageDto getOrganizationBoxUsage()


### Example

```typescript
import {
    UsageApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new UsageApi(configuration);

let organizationId: string; //Organization ID
let from: Date; //Inclusive start of the range. Defaults to 30 days before `to`. (optional) (default to undefined)
let to: Date; //Exclusive end of the range. Defaults to, and is clamped to, the current time. (optional) (default to undefined)
let sortBy: 'cpuHours' | 'memoryGibHours' | 'diskGibHours'; //Metric used to order Boxes. (optional) (default to 'cpuHours')
let sortOrder: 'asc' | 'desc'; //Sort direction. (optional) (default to 'desc')
let page: number; //1-based page number. (optional) (default to 1)
let pageSize: number; //Maximum number of Boxes to return per page. (optional) (default to 20)
let boxId: string; //Optional Box ID filter. (optional) (default to undefined)

const { status, data } = await apiInstance.getOrganizationBoxUsage(
    organizationId,
    from,
    to,
    sortBy,
    sortOrder,
    page,
    pageSize,
    boxId
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] | Organization ID | |
| **from** | [**Date**] | Inclusive start of the range. Defaults to 30 days before &#x60;to&#x60;. | (optional) defaults to undefined|
| **to** | [**Date**] | Exclusive end of the range. Defaults to, and is clamped to, the current time. | (optional) defaults to undefined|
| **sortBy** | [**&#39;cpuHours&#39; &#124; &#39;memoryGibHours&#39; &#124; &#39;diskGibHours&#39;**] | Metric used to order Boxes. | (optional) defaults to 'cpuHours'|
| **sortOrder** | [**&#39;asc&#39; &#124; &#39;desc&#39;**] | Sort direction. | (optional) defaults to 'desc'|
| **page** | [**number**] | 1-based page number. | (optional) defaults to 1|
| **pageSize** | [**number**] | Maximum number of Boxes to return per page. | (optional) defaults to 20|
| **boxId** | [**string**] | Optional Box ID filter. | (optional) defaults to undefined|


### Return type

**OrganizationUsageDto**

### Authorization

[bearer](../README.md#bearer), [oauth2](../README.md#oauth2)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Archived resource usage totals and a paginated per-Box breakdown over the range. |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **getOrganizationUsageConcurrency**
> UsageConcurrencySeriesDto getOrganizationUsageConcurrency()


### Example

```typescript
import {
    UsageApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new UsageApi(configuration);

let organizationId: string; //Organization ID
let from: Date; //Inclusive start of the requested timeline. Defaults to 30 days before `to`. (optional) (default to undefined)
let to: Date; //Inclusive end of the requested timeline. Defaults to the current time. (optional) (default to undefined)
let granularity: 'hour' | 'day'; //Spacing between concurrency snapshots. (optional) (default to 'day')

const { status, data } = await apiInstance.getOrganizationUsageConcurrency(
    organizationId,
    from,
    to,
    granularity
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] | Organization ID | |
| **from** | [**Date**] | Inclusive start of the requested timeline. Defaults to 30 days before &#x60;to&#x60;. | (optional) defaults to undefined|
| **to** | [**Date**] | Inclusive end of the requested timeline. Defaults to the current time. | (optional) defaults to undefined|
| **granularity** | [**&#39;hour&#39; &#124; &#39;day&#39;**] | Spacing between concurrency snapshots. | (optional) defaults to 'day'|


### Return type

**UsageConcurrencySeriesDto**

### Authorization

[bearer](../README.md#bearer), [oauth2](../README.md#oauth2)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Compute-bearing box usage periods sampled as a bounded concurrency series. |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

