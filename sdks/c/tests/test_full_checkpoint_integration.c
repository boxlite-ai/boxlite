/**
 * BoxLite C SDK - full memory checkpoint export and cross-box restore on KVM.
 *
 * Uses the pure C11 Native API (post-and-drain callbacks +
 * boxlite_execution_on_result) against a real Native VMM box with VMM_KERNEL
 * and custom-kernel enabled. Prints SKIP and exits 0 when run outside Linux
 * x86_64, without read-write /dev/kvm, or without a valid VMM_KERNEL file.
 */

#if !defined(_XOPEN_SOURCE) || _XOPEN_SOURCE < 700
#undef _XOPEN_SOURCE
#define _XOPEN_SOURCE 700
#endif
#if defined(__APPLE__) && !defined(_DARWIN_C_SOURCE)
// System feature-test macro; its reserved spelling is required by Darwin.
// NOLINTNEXTLINE(bugprone-reserved-identifier,cert-dcl37-c,cert-dcl51-cpp)
#define _DARWIN_C_SOURCE
#endif

#include "boxlite.h"

#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <inttypes.h>
#include <limits.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define CKPT_IMAGE "alpine:3.19"
#define CKPT_DISK_SENTINEL_PATH "/var/tmp/ckpt_disk_sentinel"
#define CKPT_RAM_MOUNT_PATH "/dev/shm"
#define CKPT_RAM_SENTINEL_PATH "/dev/shm/ckpt_ram_sentinel"
#define CKPT_PID_FILE "/tmp/ckpt_pid"
#define CKPT_TICK_FILE "/tmp/ckpt_tick"
#define CKPT_RESTORED_DISK_MARKER "/var/tmp/ckpt_restored_only"
#define CKPT_RESTORED_RAM_MARKER "/dev/shm/ckpt_ram_restored_only"
#define CKPT_SOURCE_DISK_MARKER "/var/tmp/ckpt_source_only"
#define CKPT_SOURCE_RAM_MARKER "/dev/shm/ckpt_ram_source_only"
#define CKPT_DISK_SENTINEL "disk-sentinel-v1"
#define CKPT_RAM_SENTINEL "ram-sentinel-v1"

#if defined(__GNUC__) || defined(__clang__)
static void log_err(const char *, ...) __attribute__((format(printf, 1, 2)));
#endif

static void log_err(const char *fmt, ...) {
  char buf[9216] = {0};
  va_list args;
  va_start(args, fmt);
  /* vsnprintf is bounded here and Annex K's vsnprintf_s is unavailable on
   * glibc. */
  int n =
      vsnprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
          buf, sizeof(buf), fmt, args);
  va_end(args);
  if (n > 0) {
    fputs(buf, stderr);
  }
}

#define CHECK(cond)                                                            \
  do {                                                                         \
    if (!(cond)) {                                                             \
      log_err("FAIL at %s:%d: %s\n", __FILE__, __LINE__, #cond);               \
      goto cleanup;                                                            \
    }                                                                          \
  } while (0)

#if defined(__linux__) && defined(__x86_64__)
static int platform_supported(void) { return 1; }
#else
static int platform_supported(void) { return 0; }
#endif

static void copy_str(char *dst, size_t cap, const char *src) {
  if (cap == 0) {
    return;
  }
  if (src == NULL) {
    dst[0] = '\0';
    return;
  }
  size_t used = 0;
  while (used + 1 < cap && src[used] != '\0') {
    dst[used] = src[used];
    used++;
  }
  dst[used] = '\0';
}

static void record_error(BoxliteErrorCode *out_code, char *out_msg,
                         size_t msg_cap, const CBoxliteError *error) {
  if (error == NULL) {
    *out_code = Internal;
    copy_str(out_msg, msg_cap, "(null error)");
    return;
  }
  *out_code = error->code;
  copy_str(out_msg, msg_cap, error->message);
}

static int has_suffix(const char *str, const char *suffix) {
  size_t str_len = strlen(str);
  size_t suf_len = strlen(suffix);
  if (str_len < suf_len) {
    return 0;
  }
  return strcmp(str + (str_len - suf_len), suffix) == 0;
}

static int is_ascii_space(unsigned char ch) {
  return ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' || ch == '\v' ||
         ch == '\f';
}

static int is_ascii_digit(unsigned char ch) { return ch >= '0' && ch <= '9'; }

static int parse_u64_trimmed(const char *raw, uint64_t *out) {
  if (raw == NULL || out == NULL) {
    return 0;
  }
  const char *p = raw;
  while (is_ascii_space((unsigned char)*p)) {
    p++;
  }
  if (*p == '\0' || !is_ascii_digit((unsigned char)*p)) {
    return 0;
  }
  errno = 0;
  char *end = NULL;
  unsigned long long val = strtoull(p, &end, 10);
  if (errno != 0 || end == p) {
    return 0;
  }
  while (is_ascii_space((unsigned char)*end)) {
    end++;
  }
  if (*end != '\0') {
    return 0;
  }
  *out = (uint64_t)val;
  return 1;
}

static int parse_two_u64(const char *raw, uint64_t *first, uint64_t *second) {
  if (raw == NULL || first == NULL || second == NULL) {
    return 0;
  }
  const char *p = raw;
  while (is_ascii_space((unsigned char)*p)) {
    p++;
  }
  if (*p == '\0' || !is_ascii_digit((unsigned char)*p)) {
    return 0;
  }
  errno = 0;
  char *end = NULL;
  unsigned long long a = strtoull(p, &end, 10);
  if (errno != 0 || end == p) {
    return 0;
  }
  p = end;
  if (!is_ascii_space((unsigned char)*p)) {
    return 0;
  }
  while (is_ascii_space((unsigned char)*p)) {
    p++;
  }
  if (*p == '\0' || !is_ascii_digit((unsigned char)*p)) {
    return 0;
  }
  errno = 0;
  unsigned long long b = strtoull(p, &end, 10);
  if (errno != 0 || end == p) {
    return 0;
  }
  while (is_ascii_space((unsigned char)*end)) {
    end++;
  }
  if (*end != '\0') {
    return 0;
  }
  *first = (uint64_t)a;
  *second = (uint64_t)b;
  return 1;
}

static void trim_trailing_ws(char *s) {
  size_t len = strlen(s);
  while (len > 0 && is_ascii_space((unsigned char)s[len - 1])) {
    s[--len] = '\0';
  }
}

typedef struct BoxSeen {
  int done;
  BoxliteErrorCode code;
  char message[512];
  CBoxHandle *box;
} BoxSeen;

typedef struct UnitSeen {
  int done;
  BoxliteErrorCode code;
  char message[512];
} UnitSeen;

typedef struct InfoSeen {
  int done;
  BoxliteErrorCode code;
  char message[512];
  int running;
  char status[64];
} InfoSeen;

typedef struct ExportSeen {
  int done;
  BoxliteErrorCode code;
  char message[512];
  char path[PATH_MAX];
} ExportSeen;

typedef struct SyncSeen {
  int done;
  BoxliteErrorCode code;
  char message[512];
  int has_result;
  int exit_code;
  bool stdout_truncated;
  char stdout_buf[4096];
  char stderr_buf[4096];
} SyncSeen;

static void on_box(CBoxHandle *box, CBoxliteError *error, void *user_data) {
  BoxSeen *seen = user_data;
  record_error(&seen->code, seen->message, sizeof(seen->message), error);
  seen->box = box;
  seen->done = 1;
}

static void on_unit(CBoxliteError *error, void *user_data) {
  UnitSeen *seen = user_data;
  record_error(&seen->code, seen->message, sizeof(seen->message), error);
  seen->done = 1;
}

static void on_info(CBoxInfo *info, CBoxliteError *error, void *user_data) {
  InfoSeen *seen = user_data;
  record_error(&seen->code, seen->message, sizeof(seen->message), error);
  if (info != NULL) {
    seen->running = info->running;
    copy_str(seen->status, sizeof(seen->status), info->status);
    boxlite_free_box_info(info);
  }
  seen->done = 1;
}

static void on_export(char *path, CBoxliteError *error, void *user_data) {
  ExportSeen *seen = user_data;
  record_error(&seen->code, seen->message, sizeof(seen->message), error);
  if (path != NULL) {
    copy_str(seen->path, sizeof(seen->path), path);
    boxlite_free_string(path);
  }
  seen->done = 1;
}

static void on_sync_exec(CSyncExecResult *result, CBoxliteError *error,
                         void *user_data) {
  SyncSeen *seen = user_data;
  record_error(&seen->code, seen->message, sizeof(seen->message), error);
  if (result != NULL) {
    seen->has_result = 1;
    seen->exit_code = result->exit_code;
    seen->stdout_truncated = result->stdout_truncated;
    copy_str(seen->stdout_buf, sizeof(seen->stdout_buf), result->stdout_text);
    copy_str(seen->stderr_buf, sizeof(seen->stderr_buf), result->stderr_text);
    boxlite_free_sync_exec_result(result);
  }
  seen->done = 1;
}

static int drain_until_done(CBoxliteRuntime *runtime, const int *done,
                            const char *what) {
  for (int attempt = 0; attempt < 600 && !*done; attempt++) {
    CBoxliteError err = {0};
    int dispatched = boxlite_runtime_drain(runtime, 500, &err);
    if (dispatched < 0) {
      log_err("drain failed waiting for %s: %s\n", what,
              err.message ? err.message : "(no message)");
      boxlite_error_free(&err);
      return 0;
    }
    boxlite_error_free(&err);
  }
  if (!*done) {
    log_err("timeout waiting for %s\n", what);
    return 0;
  }
  return 1;
}

/* Keep every async callback user_data alive until after boxlite_runtime_free
 * returns, so a late callback after a drain timeout cannot write into a
 * destroyed stack frame during cleanup. */
typedef struct CallbackSlot {
  struct CallbackSlot *next;
  void *ptr;
} CallbackSlot;

typedef struct TestCtx {
  CBoxliteRuntime *runtime;
  CallbackSlot *slots;
} TestCtx;

static void *alloc_callback_state(TestCtx *ctx, size_t size) {
  CallbackSlot *slot = calloc(1, sizeof(*slot));
  if (slot == NULL) {
    return NULL;
  }
  void *ptr = calloc(1, size);
  if (ptr == NULL) {
    free(slot);
    return NULL;
  }
  slot->ptr = ptr;
  slot->next = ctx->slots;
  ctx->slots = slot;
  return ptr;
}

static void free_callback_slots(TestCtx *ctx) {
  CallbackSlot *cur = ctx->slots;
  ctx->slots = NULL;
  while (cur != NULL) {
    CallbackSlot *next = cur->next;
    free(cur->ptr);
    free(cur);
    cur = next;
  }
}

static int run_shell(TestCtx *ctx, CBoxHandle *box, const char *label,
                     const char *script, char *out_buf, size_t out_cap) {
  const char *args[2] = {"-c", script};
  BoxliteCommand cmd = {0};
  cmd.command = "/bin/sh";
  cmd.args = args;
  cmd.argc = 2;
  cmd.timeout_secs = 60.0;
  const CExecOptions options = {.sync = 1};

  SyncSeen *seen = alloc_callback_state(ctx, sizeof(*seen));
  if (seen == NULL) {
    log_err("%s: out of memory allocating SyncSeen\n", label);
    return 0;
  }
  CBoxliteError err = {0};
  CExecutionHandle *execution = NULL;
  if (boxlite_box_exec_with_options(box, &cmd, &options, &execution, &err) !=
          Ok ||
      boxlite_execution_on_result(execution, on_sync_exec, seen, &err) != Ok) {
    log_err("%s: queue sync exec failed: %s\n", label,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    boxlite_execution_free(execution);
    return 0;
  }
  boxlite_execution_free(execution);
  boxlite_error_free(&err);

  if (!drain_until_done(ctx->runtime, &seen->done, label)) {
    return 0;
  }
  if (seen->code != Ok || !seen->has_result) {
    log_err("%s: sync exec error (%d): %s\n", label, (int)seen->code,
            seen->message);
    return 0;
  }
  if (seen->exit_code != 0) {
    log_err("%s: exit code %d\nstdout: %s\nstderr: %s\n", label,
            seen->exit_code, seen->stdout_buf, seen->stderr_buf);
    return 0;
  }
  if (seen->stdout_truncated) {
    log_err("%s: stdout truncated\n", label);
    return 0;
  }
  if (out_buf != NULL && out_cap > 0) {
    copy_str(out_buf, out_cap, seen->stdout_buf);
  }
  return 1;
}

static int check_box_running(TestCtx *ctx, CBoxHandle *box, const char *label) {
  InfoSeen *seen = alloc_callback_state(ctx, sizeof(*seen));
  if (seen == NULL) {
    log_err("%s: out of memory allocating InfoSeen\n", label);
    return 0;
  }
  CBoxliteError err = {0};
  if (boxlite_box_info(box, on_info, seen, &err) != Ok) {
    log_err("%s: queue box_info failed: %s\n", label,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    return 0;
  }
  boxlite_error_free(&err);
  if (!drain_until_done(ctx->runtime, &seen->done, label)) {
    return 0;
  }
  if (seen->code != Ok) {
    log_err("%s: box_info error (%d): %s\n", label, (int)seen->code,
            seen->message);
    return 0;
  }
  if (!seen->running || strcmp(seen->status, "running") != 0) {
    log_err("%s: expected running, got status=%s running=%d\n", label,
            seen->status, seen->running);
    return 0;
  }
  return 1;
}

static int start_box(TestCtx *ctx, CBoxHandle *box, const char *label) {
  UnitSeen *seen = alloc_callback_state(ctx, sizeof(*seen));
  if (seen == NULL) {
    log_err("%s: out of memory allocating UnitSeen\n", label);
    return 0;
  }
  CBoxliteError err = {0};
  if (boxlite_start_box(box, on_unit, seen, &err) != Ok) {
    log_err("%s: queue start failed: %s\n", label,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    return 0;
  }
  boxlite_error_free(&err);
  if (!drain_until_done(ctx->runtime, &seen->done, label)) {
    return 0;
  }
  if (seen->code != Ok) {
    log_err("%s: start error (%d): %s\n", label, (int)seen->code,
            seen->message);
    return 0;
  }
  return 1;
}

static int stop_box(TestCtx *ctx, CBoxHandle *box, const char *label) {
  UnitSeen *seen = alloc_callback_state(ctx, sizeof(*seen));
  if (seen == NULL) {
    log_err("%s: out of memory allocating UnitSeen\n", label);
    return 0;
  }
  CBoxliteError err = {0};
  if (boxlite_stop_box(box, on_unit, seen, &err) != Ok) {
    log_err("%s: queue stop failed: %s\n", label,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    return 0;
  }
  boxlite_error_free(&err);
  if (!drain_until_done(ctx->runtime, &seen->done, label)) {
    return 0;
  }
  if (seen->code != Ok) {
    log_err("%s: stop error (%d): %s\n", label, (int)seen->code, seen->message);
    return 0;
  }
  return 1;
}

static int remove_box(TestCtx *ctx, const char *box_id, int force,
                      const char *label) {
  UnitSeen *seen = alloc_callback_state(ctx, sizeof(*seen));
  if (seen == NULL) {
    log_err("%s: out of memory allocating UnitSeen\n", label);
    return 0;
  }
  CBoxliteError err = {0};
  if (boxlite_remove(ctx->runtime, box_id, force, on_unit, seen, &err) != Ok) {
    log_err("%s: queue remove failed: %s\n", label,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    return 0;
  }
  boxlite_error_free(&err);
  if (!drain_until_done(ctx->runtime, &seen->done, label)) {
    return 0;
  }
  if (seen->code != Ok) {
    log_err("%s: remove error (%d): %s\n", label, (int)seen->code,
            seen->message);
    return 0;
  }
  return 1;
}

static int build_liveness_script(char *dst, size_t cap, uint64_t pid) {
  /* snprintf is bounded here and Annex K's snprintf_s is unavailable on
   * glibc; callers check truncation. */
  int n =
      snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
          dst, cap,
          "stat_line=$(cat /proc/%" PRIu64 "/stat) && "
          "state=${stat_line##*) } && "
          "state=${state%%%% *} && "
          "test -n \"$state\" && test \"$state\" != \"Z\" && "
          "cmdline=$(tr '\\0' ' ' < /proc/%" PRIu64 "/cmdline) && "
          "case \"$cmdline\" in *%s*%s*) printf '%%s' \"$state\" ;; "
          "*) echo \"unexpected cmdline: $cmdline\"; exit 1 ;; esac",
          pid, pid, CKPT_PID_FILE, CKPT_TICK_FILE);
  return n > 0 && (size_t)n < cap;
}

static int remove_entry(const char *path, const struct stat *statbuf,
                        int typeflag, struct FTW *ftwbuf) {
  (void)statbuf;
  (void)typeflag;
  (void)ftwbuf;
  return remove(path);
}

static int remove_tree(const char *path) {
  if (nftw(path, remove_entry, 32, FTW_DEPTH | FTW_PHYS) != 0) {
    log_err("cleanup failed removing %s: %s\n", path, strerror(errno));
    return 0;
  }
  return 1;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);

  if (!platform_supported()) {
    printf("SKIP: full memory checkpoint requires linux/amd64\n");
    return 0;
  }

  int kvm_fd = open("/dev/kvm", O_RDWR);
  if (kvm_fd < 0) {
    printf("SKIP: /dev/kvm is not read-write: %s\n", strerror(errno));
    return 0;
  }
  close(kvm_fd);

  const char *kernel_path = getenv("VMM_KERNEL");
  if (kernel_path == NULL || kernel_path[0] == '\0') {
    printf("SKIP: VMM_KERNEL is not set\n");
    return 0;
  }
  struct stat kernel_st;
  if (stat(kernel_path, &kernel_st) != 0 || !S_ISREG(kernel_st.st_mode)) {
    printf("SKIP: VMM_KERNEL path missing or not a regular file: %s\n",
           kernel_path);
    return 0;
  }

  int rc = 1;
  int home_created = 0;
  int export_created = 0;
  char home_dir[] = "/tmp/boxlite-c-ckpt-home-XXXXXX";
  char export_dir[] = "/tmp/boxlite-c-ckpt-export-XXXXXX";
  TestCtx ctx = {0};
  CAdvancedBoxOptions *adv = NULL;
  CBoxliteOptions *opts = NULL;
  CBoxHandle *source = NULL;
  CBoxHandle *restored = NULL;
  char source_id[128] = {0};
  char restored_id[128] = {0};

  CHECK(mkdtemp(home_dir) != NULL);
  home_created = 1;
  CHECK(mkdtemp(export_dir) != NULL);
  export_created = 1;

  const char *local_registry = getenv("BOXLITE_TEST_REGISTRY");
  BoxliteImageRegistry reg = {0};
  const BoxliteImageRegistry *reg_ptr = NULL;
  int reg_count = 0;
  if (local_registry != NULL && local_registry[0] != '\0') {
    reg.host = local_registry;
    reg.transport = BoxliteRegistryTransportHttp;
    reg.skip_verify = 0;
    reg.search = 1;
    reg_ptr = &reg;
    reg_count = 1;
  }

  CBoxliteError err = {0};
  BoxliteErrorCode code = boxlite_runtime_new_experimental(
      home_dir, reg_ptr, reg_count, "custom-kernel", &ctx.runtime, &err);
  if (code != Ok) {
    log_err("boxlite_runtime_new_experimental failed (%d): %s\n", (int)code,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);

  code = boxlite_advanced_options_new(&adv, &err);
  if (code != Ok) {
    log_err("boxlite_advanced_options_new failed (%d): %s\n", (int)code,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);

  code = boxlite_advanced_options_set_vmm(adv, "native", &err);
  if (code != Ok) {
    log_err("boxlite_advanced_options_set_vmm failed (%d): %s\n", (int)code,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);

  code = boxlite_advanced_options_set_kernel_path(adv, kernel_path, &err);
  if (code != Ok) {
    log_err("boxlite_advanced_options_set_kernel_path failed (%d): %s\n",
            (int)code, err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);

  code = boxlite_options_new(CKPT_IMAGE, &opts, &err);
  if (code != Ok) {
    log_err("boxlite_options_new failed (%d): %s\n", (int)code,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);

  boxlite_options_set_name(opts, "ckpt-source");
  boxlite_options_set_cpus(opts, 1.0);
  boxlite_options_set_memory(opts, 512);
  boxlite_options_set_disk_size_gb(opts, 2);
  boxlite_options_set_auto_delete_interval(opts, 0);
  boxlite_options_set_advanced(opts, adv);

  BoxSeen *create_seen = alloc_callback_state(&ctx, sizeof(*create_seen));
  CHECK(create_seen != NULL);
  code = boxlite_create_box(ctx.runtime, opts, on_box, create_seen, &err);
  if (code != Ok) {
    log_err("boxlite_create_box queue failed (%d): %s\n", (int)code,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  opts = NULL; /* Ownership transferred to runtime on Ok. */
  boxlite_error_free(&err);

  CHECK(drain_until_done(ctx.runtime, &create_seen->done, "create source box"));
  if (create_seen->code != Ok || create_seen->box == NULL) {
    log_err("create source box failed (%d): %s\n", (int)create_seen->code,
            create_seen->message);
    goto cleanup;
  }
  source = create_seen->box;

  char *raw_id = boxlite_box_id(source);
  int source_id_ok = (raw_id != NULL && raw_id[0] != '\0');
  if (source_id_ok) {
    copy_str(source_id, sizeof(source_id), raw_id);
  }
  if (raw_id != NULL) {
    boxlite_free_string(raw_id);
  }
  CHECK(source_id_ok);

  CHECK(start_box(&ctx, source, "start source box"));
  CHECK(check_box_running(&ctx, source, "source running after start"));

  /* Verify /dev/shm is tmpfs. */
  char script[1024] = {0};
  char out[512] = {0};
  /* snprintf is bounded here and Annex K's snprintf_s is unavailable on
   * glibc, so keep the explicit truncation checks below. */
  int n =
      snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
          script, sizeof(script),
          "found=0; "
          "while read -r _ mnt fstype _; do "
          "if [ \"$mnt\" = \"%s\" ] && [ \"$fstype\" = \"tmpfs\" ]; then "
          "found=1; break; "
          "fi; "
          "done < /proc/mounts; "
          "test \"$found\" -eq 1",
          CKPT_RAM_MOUNT_PATH);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, source, "verify /dev/shm is tmpfs", script, NULL, 0));

  /* Write disk/RAM sentinels synchronously, then background only the worker. */
  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script),
      "printf '%%s' '%s' > %s && sync && "
      "printf '%%s' '%s' > %s || exit 1\n"
      "sh -c 'echo $$ > %s; i=0; while true; do i=$((i+1)); "
      "echo \"$i\" > %s.tmp && mv %s.tmp %s; sleep 0.2; done' "
      "</dev/null >/dev/null 2>&1 &",
      CKPT_DISK_SENTINEL, CKPT_DISK_SENTINEL_PATH, CKPT_RAM_SENTINEL,
      CKPT_RAM_SENTINEL_PATH, CKPT_PID_FILE, CKPT_TICK_FILE, CKPT_TICK_FILE,
      CKPT_TICK_FILE);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, source, "seed sentinels and start tick worker", script,
                  NULL, 0));

  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script),
      "i=0; while [ \"$i\" -lt 50 ]; do "
      "if [ -s %s ] && [ -s %s ]; then "
      "pid=$(cat %s); tick=$(cat %s); "
      "if [ -d \"/proc/$pid\" ] && [ \"$tick\" -ge 2 ]; then "
      "printf '%%s %%s' \"$pid\" \"$tick\"; exit 0; "
      "fi; "
      "fi; "
      "i=$((i+1)); sleep 0.1; "
      "done; "
      "exit 1",
      CKPT_PID_FILE, CKPT_TICK_FILE, CKPT_PID_FILE, CKPT_TICK_FILE);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, source, "wait for worker tick >= 2", script, out,
                  sizeof(out)));

  uint64_t src_pid = 0;
  uint64_t tick_before_export = 0;
  CHECK(parse_two_u64(out, &src_pid, &tick_before_export));
  CHECK(tick_before_export >= 2);

  CHECK(build_liveness_script(script, sizeof(script), src_pid));
  CHECK(run_shell(&ctx, source, "verify source worker alive", script, out,
                  sizeof(out)));
  trim_trailing_ws(out);
  CHECK(strcmp(out, "Z") != 0);

  /* Export full memory checkpoint while Box A is running. */
  CExportOptions export_opts = {.include_memory = 1};
  ExportSeen *export_seen = alloc_callback_state(&ctx, sizeof(*export_seen));
  CHECK(export_seen != NULL);
  code = boxlite_box_export_with_options(source, export_dir, &export_opts,
                                         on_export, export_seen, &err);
  if (code != Ok) {
    log_err("boxlite_box_export_with_options queue failed (%d): %s\n",
            (int)code, err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);
  CHECK(drain_until_done(ctx.runtime, &export_seen->done,
                         "export full checkpoint"));
  if (export_seen->code != Ok || export_seen->path[0] == '\0') {
    log_err("export full checkpoint failed (%d): %s\n", (int)export_seen->code,
            export_seen->message);
    goto cleanup;
  }

  struct stat archive_st;
  CHECK(stat(export_seen->path, &archive_st) == 0);
  CHECK(S_ISREG(archive_st.st_mode));
  CHECK(archive_st.st_size > 0);
  CHECK(has_suffix(export_seen->path, ".boxlite"));

  /* Source Box A remains running and worker remains alive after export. */
  CHECK(check_box_running(&ctx, source, "source running after export"));
  CHECK(build_liveness_script(script, sizeof(script), src_pid));
  CHECK(run_shell(&ctx, source, "verify source worker alive after export",
                  script, out, sizeof(out)));
  trim_trailing_ws(out);
  CHECK(strcmp(out, "Z") != 0);

  /* Import into new Box B and start it. */
  BoxSeen *import_seen = alloc_callback_state(&ctx, sizeof(*import_seen));
  CHECK(import_seen != NULL);
  code = boxlite_runtime_import(ctx.runtime, export_seen->path, "restored-box",
                                on_box, import_seen, &err);
  if (code != Ok) {
    log_err("boxlite_runtime_import queue failed (%d): %s\n", (int)code,
            err.message ? err.message : "(no message)");
    boxlite_error_free(&err);
    goto cleanup;
  }
  boxlite_error_free(&err);
  CHECK(drain_until_done(ctx.runtime, &import_seen->done, "import checkpoint"));
  if (import_seen->code != Ok || import_seen->box == NULL) {
    log_err("import checkpoint failed (%d): %s\n", (int)import_seen->code,
            import_seen->message);
    goto cleanup;
  }
  restored = import_seen->box;

  raw_id = boxlite_box_id(restored);
  int restored_id_ok = (raw_id != NULL && raw_id[0] != '\0');
  if (restored_id_ok) {
    copy_str(restored_id, sizeof(restored_id), raw_id);
  }
  if (raw_id != NULL) {
    boxlite_free_string(raw_id);
  }
  CHECK(restored_id_ok);
  CHECK(strcmp(restored_id, source_id) != 0);

  char *raw_name = boxlite_box_name(restored);
  int name_ok = (raw_name != NULL && strcmp(raw_name, "restored-box") == 0);
  if (raw_name != NULL) {
    boxlite_free_string(raw_name);
  }
  CHECK(name_ok);

  CHECK(start_box(&ctx, restored, "start restored box"));
  CHECK(check_box_running(&ctx, restored, "restored running after start"));

  /* Verify restored PID, RAM sentinel, disk sentinel, and tick progression. */
  CHECK(build_liveness_script(script, sizeof(script), src_pid));
  CHECK(run_shell(&ctx, restored, "verify restored worker alive", script, out,
                  sizeof(out)));
  trim_trailing_ws(out);
  CHECK(strcmp(out, "Z") != 0);

  CHECK(run_shell(&ctx, restored, "read restored pid", "cat " CKPT_PID_FILE,
                  out, sizeof(out)));
  uint64_t restored_pid = 0;
  CHECK(parse_u64_trimmed(out, &restored_pid));
  CHECK(restored_pid == src_pid);

  CHECK(run_shell(&ctx, restored, "read restored RAM sentinel",
                  "cat " CKPT_RAM_SENTINEL_PATH, out, sizeof(out)));
  CHECK(strcmp(out, CKPT_RAM_SENTINEL) == 0);

  CHECK(run_shell(&ctx, restored, "read restored disk sentinel",
                  "cat " CKPT_DISK_SENTINEL_PATH, out, sizeof(out)));
  CHECK(strcmp(out, CKPT_DISK_SENTINEL) == 0);

  CHECK(run_shell(&ctx, restored, "read post-restore tick baseline",
                  "cat " CKPT_TICK_FILE, out, sizeof(out)));
  uint64_t post_restore_tick_base = 0;
  CHECK(parse_u64_trimmed(out, &post_restore_tick_base));
  CHECK(post_restore_tick_base >= tick_before_export);

  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script),
      "i=0; while [ \"$i\" -lt 50 ]; do "
      "tick=$(cat %s); "
      "if [ \"$tick\" -gt %" PRIu64 " ]; then "
      "printf '%%s' \"$tick\"; exit 0; "
      "fi; "
      "i=$((i+1)); sleep 0.1; "
      "done; "
      "exit 1",
      CKPT_TICK_FILE, post_restore_tick_base);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, restored, "wait for restored tick to advance", script,
                  out, sizeof(out)));
  uint64_t tick_after_restore = 0;
  CHECK(parse_u64_trimmed(out, &tick_after_restore));
  CHECK(tick_after_restore > post_restore_tick_base);

  /* Bidirectional isolation between Box B and Box A. */
  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script),
      "printf 'restored-only' > %s && sync && "
      "printf 'restored-only' > %s",
      CKPT_RESTORED_DISK_MARKER, CKPT_RESTORED_RAM_MARKER);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, restored, "write restored-only markers", script, NULL,
                  0));

  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script), "test ! -e %s && test ! -e %s && cat %s",
      CKPT_RESTORED_DISK_MARKER, CKPT_RESTORED_RAM_MARKER,
      CKPT_DISK_SENTINEL_PATH);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, source, "verify restored-only markers absent on source",
                  script, out, sizeof(out)));
  CHECK(strcmp(out, CKPT_DISK_SENTINEL) == 0);

  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script),
      "printf 'source-only' > %s && sync && "
      "printf 'source-only' > %s",
      CKPT_SOURCE_DISK_MARKER, CKPT_SOURCE_RAM_MARKER);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, source, "write source-only markers", script, NULL, 0));

  n = snprintf( // NOLINT(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
      script, sizeof(script), "test ! -e %s && test ! -e %s && cat %s",
      CKPT_SOURCE_DISK_MARKER, CKPT_SOURCE_RAM_MARKER, CKPT_DISK_SENTINEL_PATH);
  CHECK(n > 0 && (size_t)n < sizeof(script));
  CHECK(run_shell(&ctx, restored,
                  "verify source-only markers absent on restored", script, out,
                  sizeof(out)));
  CHECK(strcmp(out, CKPT_DISK_SENTINEL) == 0);

  /* Stop and remove both boxes. */
  CHECK(stop_box(&ctx, restored, "stop restored box"));
  CHECK(stop_box(&ctx, source, "stop source box"));
  CHECK(remove_box(&ctx, restored_id, 1, "remove restored box"));
  restored_id[0] = '\0';
  CHECK(remove_box(&ctx, source_id, 1, "remove source box"));
  source_id[0] = '\0';

  printf("PASS: full memory checkpoint export and cross-box restore\n");
  rc = 0;

cleanup:
  if (ctx.runtime != NULL) {
    if (restored_id[0] != '\0') {
      (void)remove_box(&ctx, restored_id, 1, "cleanup remove restored box");
    }
    if (source_id[0] != '\0') {
      (void)remove_box(&ctx, source_id, 1, "cleanup remove source box");
    }
  }
  if (restored != NULL) {
    boxlite_box_free(restored);
  }
  if (source != NULL) {
    boxlite_box_free(source);
  }
  if (opts != NULL) {
    boxlite_options_free(opts);
  }
  if (adv != NULL) {
    boxlite_advanced_options_free(adv);
  }
  if (ctx.runtime != NULL) {
    boxlite_runtime_free(ctx.runtime);
  }
  free_callback_slots(&ctx);
  if (export_created && !remove_tree(export_dir)) {
    rc = 1;
  }
  if (home_created && !remove_tree(home_dir)) {
    rc = 1;
  }
  return rc;
}
