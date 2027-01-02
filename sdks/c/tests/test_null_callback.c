/**
 * BoxLite C SDK — NULL-callback rejection (Codex finding #3 reproducer)
 *
 * The async FFI entrypoints take callback parameters that, on the Rust side,
 * are typed as `Option<extern "C" fn(...)>`. Passing NULL from C must yield
 * a synchronous BoxliteErrorCode_InvalidArgument, never UB.
 *
 * BEFORE FIX: typedefs were bare `extern "C" fn(...)` (non-null by Rust ABI).
 * Passing NULL invoked UB the moment Rust tried to load/store the parameter,
 * and dispatch eventually called a NULL fn pointer → segfault.
 * AFTER FIX: typedefs are `Option<extern "C" fn(...)>`; cbindgen still emits
 * `void (*cb)(...)` in the C header so this file compiles unchanged. Rust
 * receives `None` via NPO and the entrypoint returns InvalidArgument.
 */

/* Darwin hides mkdtemp when the test build sets _XOPEN_SOURCE. */
#ifndef _DARWIN_C_SOURCE
// NOLINTNEXTLINE(bugprone-reserved-identifier,cert-dcl37-c,cert-dcl51-cpp)
#define _DARWIN_C_SOURCE
#endif

#include "boxlite.h"
#include <assert.h>
#include <ftw.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static char home_dir[PATH_MAX];

static int remove_entry(const char *path, const struct stat *statbuf,
                        int typeflag, struct FTW *ftwbuf) {
  (void)statbuf;
  (void)typeflag;
  (void)ftwbuf;
  return remove(path);
}

static void cleanup_home(void) {
  if (nftw(home_dir, remove_entry, 32, FTW_DEPTH | FTW_PHYS) != 0) {
    perror("remove runtime home");
    abort();
  }
}

static const char *temp_home_dir(void) {
  const char *tmp = getenv("TMPDIR");
  if (!tmp || !*tmp) {
    tmp = "/tmp";
  }
  int len =
      snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
          home_dir, sizeof(home_dir), "%s/boxlite-c-null-cb-XXXXXX", tmp);
  if (len < 0 || (size_t)len >= sizeof(home_dir)) {
    fputs("Runtime home path too long\n", stderr);
    exit(1);
  }
  if (!mkdtemp(home_dir)) {
    perror("mkdtemp");
    exit(1);
  }
  if (atexit(cleanup_home) != 0) {
    cleanup_home();
    exit(1);
  }
  return home_dir;
}

static CBoxliteRuntime *new_runtime(void) {
  CBoxliteRuntime *rt = NULL;
  CBoxliteError err = (CBoxliteError){0};
  BoxliteErrorCode code =
      boxlite_runtime_new(temp_home_dir(), NULL, 0, &rt, &err);
  if (code != Ok) {
    printf("runtime_new failed: code=%d msg=%s\n", code,
           err.message ? err.message : "<none>");
    boxlite_error_free(&err);
    exit(1);
  }
  return rt;
}

static void assert_null_cb_rejected(BoxliteErrorCode code, CBoxliteError *err,
                                    const char *which) {
  if (code != InvalidArgument) {
    printf("%s: expected InvalidArgument (5), got code=%d msg=%s\n", which,
           code, err->message ? err->message : "<none>");
    exit(1);
  }
  if (err->message == NULL || strstr(err->message, "cb") == NULL) {
    printf("%s: error message should mention 'cb' but was: %s\n", which,
           err->message ? err->message : "<none>");
    exit(1);
  }
  printf("  [ok] %s -> InvalidArgument: %s\n", which, err->message);
  boxlite_error_free(err);
}

static void test_create_box_null_cb(CBoxliteRuntime *rt) {
  CBoxliteOptions *opts = NULL;
  CBoxliteError err = (CBoxliteError){0};
  BoxliteErrorCode oc = boxlite_options_new("alpine:latest", &opts, &err);
  assert(oc == Ok);

  assert(boxlite_options_set_outbound_proxy(opts, NULL, "proxy") ==
         InvalidArgument);
  assert(boxlite_options_set_outbound_proxy(opts, "office", "blocked") == Ok);
  const char *hosts[] = {"example.com"};
  boxlite_options_add_secret(opts, "legacy", "value", "${LEGACY}", hosts, 1);
  const char *header_names[] = {"X-Api-Key"};
  const char *header_templates[] = {"{value}"};
  boxlite_options_add_secret_with_headers(opts, "custom", "value", "${CUSTOM}",
                                          hosts, 1, header_names,
                                          header_templates, 1);

  err = (CBoxliteError){0};
  BoxliteErrorCode code = boxlite_create_box(rt, opts, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_create_box(cb=NULL)");

  /* opts is only consumed by boxlite_create_box on success — free here. */
  boxlite_options_free(opts);
}

static void test_runtime_metrics_null_cb(CBoxliteRuntime *rt) {
  CBoxliteError err = (CBoxliteError){0};
  BoxliteErrorCode code = boxlite_runtime_metrics(rt, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_runtime_metrics(cb=NULL)");
}

static void test_list_info_null_cb(CBoxliteRuntime *rt) {
  CBoxliteError err = (CBoxliteError){0};
  BoxliteErrorCode code = boxlite_list_info(rt, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_list_info(cb=NULL)");
}

static void test_runtime_shutdown_null_cb(CBoxliteRuntime *rt) {
  CBoxliteError err = (CBoxliteError){0};
  BoxliteErrorCode code = boxlite_runtime_shutdown(rt, 0, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_runtime_shutdown(cb=NULL)");
}

static void test_mounts_null_cb(void) {
  CBoxliteError err = (CBoxliteError){0};
  BoxliteErrorCode code =
      boxlite_box_mount_add(NULL, "/host", "/target", false, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_box_mount_add(cb=NULL)");
  code = boxlite_box_mount_add_managed_volume(NULL, "data", NULL, "/target",
                                              false, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err,
                          "boxlite_box_mount_add_managed_volume(cb=NULL)");
  code = boxlite_box_mount_add_managed_volume(NULL, "data", "team", "/target",
                                              false, NULL, NULL, &err);
  assert_null_cb_rejected(
      code, &err, "boxlite_box_mount_add_managed_volume(sub_path, cb=NULL)");
  code = boxlite_box_mount_remove(NULL, "/target", NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_box_mount_remove(cb=NULL)");
  code = boxlite_box_mount_list(NULL, NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_box_mount_list(cb=NULL)");
  code = boxlite_box_mount_get(NULL, "/target", NULL, NULL, &err);
  assert_null_cb_rejected(code, &err, "boxlite_box_mount_get(cb=NULL)");
}

int main(void) {
  printf("\n═══════════════════════════════════════\n");
  printf("  BoxLite C SDK - NULL callback rejection\n");
  printf("═══════════════════════════════════════\n\n");

  CBoxliteRuntime *rt = new_runtime();

  test_create_box_null_cb(rt);
  test_runtime_metrics_null_cb(rt);
  test_list_info_null_cb(rt);
  test_runtime_shutdown_null_cb(rt);
  test_mounts_null_cb();

  boxlite_runtime_free(rt);

  printf("\n═══════════════════════════════════════\n");
  printf("  ✅ ALL NULL-CB TESTS PASSED\n");
  printf("═══════════════════════════════════════\n");
  return 0;
}
