/**
 * BoxLite C SDK - REST runtime construction tests.
 *
 * Unit-level: REST runtime construction performs no I/O (the HTTP
 * connection is lazy, on first operation), so these run without a VM
 * or network. They exercise the opaque credential + options FFI
 * (boxlite_api_key_credential_new / boxlite_rest_options_new /
 * _set_credential / _set_prefix / boxlite_rest_runtime_new_with_options)
 * and that the resulting runtime frees via the shared
 * boxlite_runtime_free.
 */

#include "boxlite.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void test_rest_options_null_out_rejected(void) {
  printf("\nTEST: REST - null out_options is rejected\n");
  CBoxliteError error = {0};

  BoxliteErrorCode code =
      boxlite_rest_options_new("https://api.example.com", NULL, &error);

  assert(code == InvalidArgument);
  boxlite_error_free(&error);
  printf("  ✓ null out_options -> InvalidArgument\n");
}

static void test_credential_null_out_rejected(void) {
  printf("\nTEST: REST - null out_credential is rejected\n");
  CBoxliteError error = {0};

  BoxliteErrorCode code =
      boxlite_api_key_credential_new("blk_live_example", NULL, &error);

  assert(code == InvalidArgument);
  boxlite_error_free(&error);
  printf("  ✓ null out_credential -> InvalidArgument\n");
}

static void test_runtime_null_options_rejected(void) {
  printf("\nTEST: REST - null options is rejected\n");
  CBoxliteRuntime *rt = NULL;
  CBoxliteError error = {0};

  BoxliteErrorCode code =
      boxlite_rest_runtime_new_with_options(NULL, &rt, &error);

  assert(code == InvalidArgument);
  assert(rt == NULL);
  boxlite_error_free(&error);
  printf("  ✓ null options -> InvalidArgument\n");
}

static void test_rest_url_only(void) {
  printf("\nTEST: REST - url only (unauthenticated) constructs\n");
  CBoxliteRestOptions *opts = NULL;
  CBoxliteRuntime *rt = NULL;
  CBoxliteError error = {0};

  BoxliteErrorCode code =
      boxlite_rest_options_new("http://localhost:8100", &opts, &error);
  assert(code == Ok);
  assert(opts != NULL);

  code = boxlite_rest_runtime_new_with_options(opts, &rt, &error);
  assert(code == Ok);
  assert(rt != NULL);

  CBoxliteSecretHandle *secrets = NULL;
  assert(boxlite_runtime_secrets(rt, &secrets, &error) == Config);
  assert(secrets == NULL);
  boxlite_error_free(&error);

  boxlite_rest_options_free(opts);
  boxlite_runtime_free(rt);
  printf("  ✓ constructed + freed via boxlite_runtime_free\n");
}

static void test_rest_credential_and_prefix(void) {
  printf("\nTEST: REST - credential + prefix constructs\n");
  CBoxliteCredential *cred = NULL;
  CBoxliteRestOptions *opts = NULL;
  CBoxliteRuntime *rt = NULL;
  CBoxliteError error = {0};

  BoxliteErrorCode code =
      boxlite_api_key_credential_new("blk_live_example", &cred, &error);
  assert(code == Ok);
  assert(cred != NULL);

  code = boxlite_rest_options_new("https://api.example.com", &opts, &error);
  assert(code == Ok);
  assert(opts != NULL);

  boxlite_rest_options_set_credential(opts, cred);
  boxlite_rest_options_set_path_prefix(opts, "acme");

  code = boxlite_rest_runtime_new_with_options(opts, &rt, &error);
  assert(code == Ok);
  assert(rt != NULL);

  /* Options/credential are owned by the caller and freed independently;
   * the runtime keeps its own cloned reference. */
  boxlite_rest_options_free(opts);
  boxlite_credential_free(cred);
  boxlite_runtime_free(rt);
  printf("  ✓ constructed with credential + prefix + freed\n");
}

static void test_secret_handle(void) {
  CBoxliteCredential *cred = NULL;
  CBoxliteRestOptions *opts = NULL;
  CBoxliteRuntime *rt = NULL;
  CBoxliteError error = {0};
  CBoxliteSecretHandle *secrets = NULL;
  assert(boxlite_api_key_credential_new("test", &cred, &error) == Ok);
  assert(boxlite_rest_options_new("http://127.0.0.1:1", &opts, &error) == Ok);
  boxlite_rest_options_set_credential(opts, cred);
  assert(boxlite_rest_runtime_new_with_options(opts, &rt, &error) == Ok);
  boxlite_rest_options_free(opts);
  boxlite_credential_free(cred);
  assert(boxlite_runtime_secrets(rt, NULL, NULL) == InvalidArgument);
  assert(boxlite_runtime_secrets(rt, &secrets, &error) == Ok);
  assert(secrets != NULL);

  char sentinel = 0;
  char *result = &sentinel;
  const char *malformed = "{\"hosts\":\"sensitive-marker\"}";
  assert(boxlite_secret_create(secrets, malformed, &result, &error) ==
         InvalidArgument);
  assert(result == NULL && error.message != NULL);
  assert(strstr(error.message, "sensitive-marker") == NULL);
  boxlite_error_free(&error);
  const char *url_host =
      "{\"name\":\"one\",\"value\":\"secret-marker\","
      "\"hosts\":[\"https://api.example.org/v1?key=url-marker\"],"
      "\"headers\":{\"X-Key\":\"{value}\"}}";
  result = &sentinel;
  assert(boxlite_secret_create(secrets, url_host, &result, &error) ==
         InvalidArgument);
  assert(result == NULL && error.code == InvalidArgument);
  assert(error.message != NULL && strstr(error.message, "url-marker") == NULL);
  assert(strstr(error.message, "secret-marker") == NULL);
  boxlite_error_free(&error);
  const char *duplicate = "{\"name\":\"one\",\"value\":\"test\","
                          "\"hosts\":[\"trusted.example\"],"
                          "\"headers\":{\"X-Key\":\"{value}\","
                          "\"X-Key\":\"other {value}\"}}";
  assert(boxlite_secret_create(secrets, duplicate, &result, NULL) ==
         InvalidArgument);
  assert(result == NULL);
  assert(boxlite_secret_create(secrets, NULL, &result, NULL) ==
         InvalidArgument);
  assert(boxlite_secret_list(secrets, NULL, NULL) == InvalidArgument);
  assert(boxlite_secret_remove(secrets, NULL, NULL) == InvalidArgument);
  assert(boxlite_secret_remove(NULL, "id", NULL) == InvalidArgument);

  boxlite_runtime_free(rt);
  result = &sentinel;
  assert(boxlite_secret_list(secrets, &result, &error) == Stopped);
  assert(result == NULL && error.code == Stopped);
  boxlite_error_free(&error);
  boxlite_free_secret_handle(secrets);
  boxlite_free_secret_handle(NULL);
}

int main(void) {
  printf("=== BoxLite C SDK: REST runtime tests ===\n");
  test_rest_options_null_out_rejected();
  test_credential_null_out_rejected();
  test_runtime_null_options_rejected();
  test_rest_url_only();
  test_rest_credential_and_prefix();
  test_secret_handle();
  printf("\nAll REST runtime tests passed.\n");
  return 0;
}
