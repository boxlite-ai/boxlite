# WebhooksApi

All URIs are relative to *http://localhost:3000*

|Method | HTTP request | Description|
|------------- | ------------- | -------------|
|[**deleteWebhookCallback**](#deletewebhookcallback) | **DELETE** /webhooks/organizations/{organizationId}/callback | Remove the organization callback|
|[**getWebhookCallback**](#getwebhookcallback) | **GET** /webhooks/organizations/{organizationId}/callback | Get the organization webhook callback|
|[**getWebhookCallbackTest**](#getwebhookcallbacktest) | **GET** /webhooks/organizations/{organizationId}/callback/tests/{testId} | Get a callback test delivery result|
|[**getWebhookSigningSecret**](#getwebhooksigningsecret) | **GET** /webhooks/organizations/{organizationId}/callback/signing-secret | Reveal the callback signing secret|
|[**saveWebhookCallback**](#savewebhookcallback) | **PUT** /webhooks/organizations/{organizationId}/callback | Create or update the single organization callback|
|[**testWebhookCallback**](#testwebhookcallback) | **POST** /webhooks/organizations/{organizationId}/callback/test | Send a signed test to the saved callback|
|[**webhookControllerGetAppPortalAccess**](#webhookcontrollergetappportalaccess) | **POST** /webhooks/organizations/{organizationId}/app-portal-access | Get portal access with a system administrator API key|
|[**webhookControllerGetInitializationStatus**](#webhookcontrollergetinitializationstatus) | **GET** /webhooks/organizations/{organizationId}/initialization-status | Resolve the Svix application for older clients|
|[**webhookControllerGetMessageAttempts**](#webhookcontrollergetmessageattempts) | **GET** /webhooks/organizations/{organizationId}/messages/{messageId}/attempts | Get delivery attempts for a webhook message|
|[**webhookControllerGetStatus**](#webhookcontrollergetstatus) | **GET** /webhooks/status | Get webhook service status|
|[**webhookControllerInitializeWebhooks**](#webhookcontrollerinitializewebhooks) | **POST** /webhooks/organizations/{organizationId}/initialize | Ensure a Svix application exists for older clients|
|[**webhookControllerSendWebhook**](#webhookcontrollersendwebhook) | **POST** /webhooks/organizations/{organizationId}/send | Send a webhook message to an organization|

# **deleteWebhookCallback**
> deleteWebhookCallback()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.deleteWebhookCallback(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

void (empty response body)

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: Not defined


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**204** | Callback removed |  -  |
|**403** | Requires an organization owner, a key with write:webhooks, or a system administrator key |  -  |
|**409** | Callback configuration conflict |  -  |
|**503** | Webhooks are disabled or temporarily unavailable |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **getWebhookCallback**
> WebhookCallback getWebhookCallback()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.getWebhookCallback(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookCallback**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** |  |  -  |
|**403** | Requires an organization owner, a key with write:webhooks, or a system administrator key |  -  |
|**409** | Callback configuration conflict |  -  |
|**503** | Webhooks are disabled or temporarily unavailable |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **getWebhookCallbackTest**
> WebhookCallbackTest getWebhookCallbackTest()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let testId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.getWebhookCallbackTest(
    organizationId,
    testId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **testId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookCallbackTest**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** |  |  -  |
|**403** | Requires an organization owner, a key with write:webhooks, or a system administrator key |  -  |
|**404** | Unknown, expired or superseded test |  -  |
|**409** | Callback configuration conflict |  -  |
|**503** | Webhooks are disabled or temporarily unavailable |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **getWebhookSigningSecret**
> WebhookSigningSecret getWebhookSigningSecret()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.getWebhookSigningSecret(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookSigningSecret**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** |  |  -  |
|**403** | Requires an organization owner, a key with write:webhooks, or a system administrator key |  -  |
|**409** | Callback configuration conflict |  -  |
|**503** | Webhooks are disabled or temporarily unavailable |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **saveWebhookCallback**
> WebhookCallback saveWebhookCallback(saveWebhookCallback)


### Example

```typescript
import {
    WebhooksApi,
    Configuration,
    SaveWebhookCallback
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let saveWebhookCallback: SaveWebhookCallback; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.saveWebhookCallback(
    organizationId,
    saveWebhookCallback,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **saveWebhookCallback** | **SaveWebhookCallback**|  | |
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookCallback**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: application/json
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** |  |  -  |
|**202** | Synchronization pending |  -  |
|**400** | Expected a public HTTPS callback URL |  -  |
|**403** | Requires an organization owner, a key with write:webhooks, or a system administrator key |  -  |
|**409** | Callback configuration conflict |  -  |
|**503** | Webhooks are disabled or temporarily unavailable |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **testWebhookCallback**
> WebhookCallbackTest testWebhookCallback()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.testWebhookCallback(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookCallbackTest**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**202** |  |  -  |
|**403** | Requires an organization owner, a key with write:webhooks, or a system administrator key |  -  |
|**409** | Callback configuration conflict |  -  |
|**429** | Wait before sending another test |  -  |
|**503** | Webhooks are disabled or temporarily unavailable |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **webhookControllerGetAppPortalAccess**
> WebhookAppPortalAccess webhookControllerGetAppPortalAccess()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.webhookControllerGetAppPortalAccess(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookAppPortalAccess**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | App Portal access generated successfully |  -  |
|**403** | Requires a system administrator API key |  -  |
|**503** | Webhooks are disabled on this deployment (webhooks_disabled) |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **webhookControllerGetInitializationStatus**
> WebhookInitializationStatus webhookControllerGetInitializationStatus()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.webhookControllerGetInitializationStatus(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookInitializationStatus**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Webhook initialization status |  -  |
|**403** | Requires an organization owner session, a key with write:webhooks, or a system administrator key |  -  |
|**404** | Webhook initialization status not found |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **webhookControllerGetMessageAttempts**
> Array<object> webhookControllerGetMessageAttempts()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let messageId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.webhookControllerGetMessageAttempts(
    organizationId,
    messageId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **messageId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**Array<object>**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | List of delivery attempts |  -  |
|**503** | Webhooks are disabled on this deployment (webhooks_disabled) |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **webhookControllerGetStatus**
> WebhookControllerGetStatus200Response webhookControllerGetStatus()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.webhookControllerGetStatus(
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

**WebhookControllerGetStatus200Response**

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: application/json


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Webhook service status |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **webhookControllerInitializeWebhooks**
> webhookControllerInitializeWebhooks()


### Example

```typescript
import {
    WebhooksApi,
    Configuration
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.webhookControllerInitializeWebhooks(
    organizationId,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

void (empty response body)

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: Not defined
 - **Accept**: Not defined


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**201** | Webhooks initialized successfully |  -  |
|**403** | User does not have access to this organization |  -  |
|**404** | Organization not found |  -  |
|**503** | Webhooks are disabled on this deployment (webhooks_disabled) |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

# **webhookControllerSendWebhook**
> webhookControllerSendWebhook(sendWebhookDto)


### Example

```typescript
import {
    WebhooksApi,
    Configuration,
    SendWebhookDto
} from './api';

const configuration = new Configuration();
const apiInstance = new WebhooksApi(configuration);

let organizationId: string; //
let sendWebhookDto: SendWebhookDto; //
let xBoxLiteOrganizationID: string; //Use with JWT to specify the organization ID (optional) (default to undefined)

const { status, data } = await apiInstance.webhookControllerSendWebhook(
    organizationId,
    sendWebhookDto,
    xBoxLiteOrganizationID
);
```

### Parameters

|Name | Type | Description  | Notes|
|------------- | ------------- | ------------- | -------------|
| **sendWebhookDto** | **SendWebhookDto**|  | |
| **organizationId** | [**string**] |  | |
| **xBoxLiteOrganizationID** | [**string**] | Use with JWT to specify the organization ID | (optional) defaults to undefined|


### Return type

void (empty response body)

### Authorization

[bearer](../README.md#bearer)

### HTTP request headers

 - **Content-Type**: application/json
 - **Accept**: Not defined


### HTTP response details
| Status code | Description | Response headers |
|-------------|-------------|------------------|
|**200** | Webhook message sent successfully |  -  |

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

