# RunnersApi

All URIs are relative to *http://localhost:3000*

|Method | HTTP request | Description|
|------------- | ------------- | -------------|
|[**getInfoForAuthenticatedRunner**](#getinfoforauthenticatedrunner) | **GET** /runners/me | Get info for authenticated runner|
|[**getRunnerByBoxId**](#getrunnerbyboxid) | **GET** /runners/by-box/{boxId} | Get runner by box ID|
|[**getRunnerFullById**](#getrunnerfullbyid) | **GET** /runners/{id}/full | Get runner by ID|
|[**runnerHealthcheck**](#runnerhealthcheck) | **POST** /runners/healthcheck | Runner healthcheck|

# **getInfoForAuthenticatedRunner**
> RunnerFull getInfoForAuthenticatedRunner()


### Example

```typescript
import {
    RunnersApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new RunnersApi(configuration);

const { status, data } = await apiInstance.getInfoForAuthenticatedRunner();
```

### Parameters
This endpoint does not have any parameters.


### Return type

**RunnerFull**

### Authorization

[bearer](../README.md#bearer), [oauth2](../README.md#oauth2)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Runner info |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **getRunnerByBoxId**
> RunnerFull getRunnerByBoxId()


### Example

```typescript
import {
    RunnersApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new RunnersApi(configuration);

let boxId: string; //

const { status, data } = await apiInstance.getRunnerByBoxId(
    boxId
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **boxId** | [**string**] |  | |


### Return type

**RunnerFull**

### Authorization

[bearer](../README.md#bearer), [oauth2](../README.md#oauth2)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** |  |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **getRunnerFullById**
> RunnerFull getRunnerFullById()


### Example

```typescript
import {
    RunnersApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new RunnersApi(configuration);

let id: string; //Runner ID

const { status, data } = await apiInstance.getRunnerFullById(
    id
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **id** | [**string**] | Runner ID | |


### Return type

**RunnerFull**

### Authorization

[bearer](../README.md#bearer), [oauth2](../README.md#oauth2)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** |  |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **runnerHealthcheck**
> RunnerHealthcheckResponse runnerHealthcheck(runnerHealthcheck)

Endpoint for version 2 runners to send healthcheck and metrics. Updates lastChecked timestamp and runner metrics.

### Example

```typescript
import {
    RunnersApi,
    Configuration,
    RunnerHealthcheck
} from './api';

const configuration = new Configuration();
const apiInstance = new RunnersApi(configuration);

let runnerHealthcheck: RunnerHealthcheck; //

const { status, data } = await apiInstance.runnerHealthcheck(
    runnerHealthcheck
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **runnerHealthcheck** | **RunnerHealthcheck**|  | |


### Return type

**RunnerHealthcheckResponse**

### Authorization

[bearer](../README.md#bearer), [oauth2](../README.md#oauth2)

### HTTP request headers

 - **Content-Type**: application/json
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Healthcheck received, with the deployment context a startup may consume |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

