#define _POSIX_C_SOURCE 200809L
#include <boxlite.h>
#include <limits.h>
#include <string.h>
#include <time.h>

// One owner, one operation at a time. Only this thread drains the queue.
// Keep user_data alive even if the wait ends before the callback arrives.
typedef struct {
  CBoxliteRuntime *runtime;
  CBoxHandle *box;
  CBoxliteOptions *options;
  CBoxInfo *info;
  CBoxMetrics metrics;
  char *id;
  CSyncExecResult *result;
  CBoxliteError immediate;
  char *detail;
  BoxliteErrorCode code;
  bool done;
  bool stalled;
  bool authenticated;
} Session;

Session *blood_boxlite_new(void) { return calloc(1, sizeof(Session)); }

void blood_boxlite_clear(Session *s) {
  boxlite_free_box_info(s->info);
  s->info = NULL;
  boxlite_free_sync_exec_result(s->result);
  s->result = NULL;
  boxlite_error_free(&s->immediate);
  free(s->detail);
  s->detail = NULL;
}

void blood_boxlite_free(Session *s) {
  boxlite_options_free(s->options);
  boxlite_free_string(s->id);
  boxlite_box_free(s->box);
  // No other drainer exists. Closing the queue discards late events.
  boxlite_runtime_free(s->runtime);
  blood_boxlite_clear(s);
  free(s);
}

static void completed(CBoxliteError *error, void *data) {
  Session *s = data;
  s->code = error->code;
  if (error->message && !s->authenticated)
    s->detail = strdup(error->message);
  s->done = true;
}

static void created(CBoxHandle *box, CBoxliteError *error, void *data) {
  Session *s = data;
  s->box = box;
  if (box)
    s->id = boxlite_box_id(box);
  completed(error, data);
}

static void executed(CSyncExecResult *result, CBoxliteError *error,
                     void *data) {
  Session *s = data;
  s->result = result;
  completed(error, data);
}

const char *blood_boxlite_id(Session *s) {
  return s->info ? s->info->id : s->id;
}

const char *blood_boxlite_message(Session *s) {
  if (s->stalled)
    return "completion unavailable; check Box state before retrying";
  if (s->result)
    return s->result->error_message;
  // A remote error body may echo an authorization header.
  if (s->authenticated)
    return "authenticated request failed";
  return s->detail ? s->detail : s->immediate.message;
}

// Allow a cold REST exec its config fetch (300s) and command (up to 330s).
// This backstop bounds a missing callback, independently of guest deadlines.
static int wait_for(Session *s, BoxliteErrorCode submitted) {
  const int completion_timeout_secs = 900;
  if (submitted != Ok)
    return submitted;
  s->done = false;
  struct timespec start, now;
  if (clock_gettime(CLOCK_MONOTONIC, &start) == 0) {
    while (boxlite_runtime_drain(s->runtime, 10, &s->immediate) >= 0) {
      if (s->done)
        return s->code;
      if (clock_gettime(CLOCK_MONOTONIC, &now) != 0 ||
          now.tv_sec - start.tv_sec >= completion_timeout_secs)
        break;
    }
  }
  s->stalled = true;
  return Internal;
}

static BoxliteErrorCode rest_runtime(Session *s, const char *url,
                                     const char *key, const char *prefix) {
  CBoxliteRestOptions *opts = NULL;
  CBoxliteCredential *credential = NULL;
  s->authenticated = key != NULL;
  BoxliteErrorCode code = boxlite_rest_options_new(url, &opts, &s->immediate);
  if (code == Ok && key) {
    code = boxlite_api_key_credential_new(key, &credential, &s->immediate);
    if (code == Ok)
      boxlite_rest_options_set_credential(opts, credential);
    boxlite_credential_free(credential);
  }
  if (code == Ok) {
    if (prefix)
      boxlite_rest_options_set_path_prefix(opts, prefix);
    code =
        boxlite_rest_runtime_new_with_options(opts, &s->runtime, &s->immediate);
  }
  boxlite_rest_options_free(opts);
  return code;
}

typedef struct {
  double cpus;
  int32_t memory_mib;
} Resources;

static const char **strings(const uint64_t *values, size_t n) {
  if (!n)
    return NULL;
  const char **result = calloc(n, sizeof(*result));
  if (result)
    for (size_t i = 0; i < n; ++i)
      result[i] = (const char *)(uintptr_t)values[i];
  return result;
}

int blood_boxlite_setup(Session *s, const char *image, const Resources *r,
                        const char *cwd, const char *user, const uint64_t *env,
                        size_t env_len, const uint64_t *entry, size_t entry_len,
                        const uint64_t *cmd, size_t cmd_len) {
  if (entry_len > INT_MAX || cmd_len > INT_MAX || env_len % 2)
    return InvalidArgument;
  int code = boxlite_options_new(image, &s->options, &s->immediate);
  if (code != Ok)
    return code;
  CBoxliteOptions *opts = s->options;
  boxlite_options_set_auto_delete_interval(opts, 1);
  if (r->cpus)
    boxlite_options_set_cpus(opts, r->cpus);
  if (r->memory_mib)
    boxlite_options_set_memory(opts, r->memory_mib);
  if (cwd)
    boxlite_options_set_workdir(opts, cwd);
  if (user)
    boxlite_options_set_user(opts, user);
  for (size_t i = 0; i < env_len; i += 2)
    boxlite_options_add_env(opts, (const char *)(uintptr_t)env[i],
                            (const char *)(uintptr_t)env[i + 1]);
  if (entry_len) {
    const char **args = strings(entry, entry_len);
    if (!args)
      return ResourceExhausted;
    boxlite_options_set_entrypoint(opts, args, (int)entry_len);
    free(args);
  }
  if (cmd_len) {
    const char **args = strings(cmd, cmd_len);
    if (!args)
      return ResourceExhausted;
    boxlite_options_set_cmd(opts, args, (int)cmd_len);
    free(args);
  }
  return Ok;
}

int blood_boxlite_create(Session *s, const char *url, const char *key,
                         const char *prefix) {
  BoxliteErrorCode code =
      url ? rest_runtime(s, url, key, prefix)
          : boxlite_runtime_new(NULL, NULL, 0, &s->runtime, &s->immediate);
  if (code != Ok)
    return code;
  code = boxlite_create_box(s->runtime, s->options, created, s, &s->immediate);
  if (code == Ok)
    s->options = NULL; // Submission transfers ownership.
  return wait_for(s, code);
}

static void received_info(CBoxInfo *info, CBoxliteError *error, void *data) {
  Session *s = data;
  s->info = info;
  completed(error, data);
}

int blood_boxlite_info(Session *s, Resources *out) {
  if (s->stalled)
    return InvalidState;
  int code =
      wait_for(s, boxlite_box_info(s->box, received_info, s, &s->immediate));
  if (code == Ok)
    *out = (Resources){s->info->cpus, s->info->memory_mib};
  return code;
}

const char *blood_boxlite_image(Session *s) { return s->info->image; }
const char *blood_boxlite_status(Session *s) { return s->info->status; }

static void received_metrics(CBoxMetrics *metrics, CBoxliteError *error,
                             void *data) {
  Session *s = data;
  if (metrics)
    s->metrics = *metrics; // Borrowed only for the duration of this callback.
  completed(error, data);
}

typedef struct {
  int32_t commands_executed, exec_errors;
  double cpu_percent;
  int64_t memory_bytes;
} Metrics;

int blood_boxlite_metrics(Session *s, Metrics *out) {
  if (s->stalled)
    return InvalidState;
  int code = wait_for(
      s, boxlite_box_metrics(s->box, received_metrics, s, &s->immediate));
  if (code == Ok)
    *out = (Metrics){s->metrics.commands_executed, s->metrics.exec_errors,
                     s->metrics.cpu_percent, s->metrics.memory_bytes};
  return code;
}

typedef struct {
  uint64_t stdout_len, stderr_len;
  int32_t exit_code;
  uint8_t stdout_truncated, stderr_truncated;
} Output;

int blood_boxlite_exec(Session *s, const char *command, const uint64_t *args,
                       size_t count, const char *cwd, const char *user,
                       const uint64_t *env, size_t env_len, double timeout,
                       uint64_t limit, Output *out) {
  if (s->stalled)
    return InvalidState;
  if (count > INT_MAX || env_len > INT_MAX || env_len % 2)
    return InvalidArgument;
  const char **argv = strings(args, count);
  const char **pairs = strings(env, env_len);
  if ((count && !argv) || (env_len && !pairs)) {
    free(argv);
    free(pairs);
    return ResourceExhausted;
  }
  BoxliteCommand cmd = {.command = command,
                        .args = argv,
                        .argc = (int)count,
                        .workdir = cwd,
                        .user = user,
                        .env_pairs = pairs,
                        .env_count = (int)env_len,
                        .timeout_secs = timeout};
  const CExecOptions options = {.sync = 1, .max_output_bytes = limit};
  CExecutionHandle *execution = NULL;
  int code = boxlite_box_exec_with_options(s->box, &cmd, &options, &execution,
                                           &s->immediate);
  if (code == Ok)
    code = boxlite_execution_on_result(execution, executed, s, &s->immediate);
  // The submitted command and its callback outlive this handle.
  boxlite_execution_free(execution);
  free(argv);
  free(pairs);
  code = wait_for(s, code);
  if (code != Ok)
    return code;
  const CSyncExecResult *r = s->result;
  *out = (Output){r->stdout_len, r->stderr_len, r->exit_code,
                  r->stdout_truncated, r->stderr_truncated};
  return Ok;
}

int blood_boxlite_output(Session *s, uint8_t *out, size_t n, uint8_t *err,
                         size_t m) {
  const CSyncExecResult *r = s->result;
  if (n != r->stdout_len || m != r->stderr_len)
    return Internal;
  for (size_t i = 0; i < n; ++i)
    out[i] = (uint8_t)r->stdout_text[i];
  for (size_t i = 0; i < m; ++i)
    err[i] = (uint8_t)r->stderr_text[i];
  return Ok;
}

int blood_boxlite_copy_in(Session *s, const char *host, const char *guest) {
  if (s->stalled)
    return InvalidState;
  return wait_for(
      s, boxlite_copy_into(s->box, host, guest, completed, s, &s->immediate));
}

int blood_boxlite_copy_out(Session *s, const char *guest, const char *host) {
  if (s->stalled)
    return InvalidState;
  return wait_for(
      s, boxlite_copy_out(s->box, guest, host, completed, s, &s->immediate));
}

int blood_boxlite_start(Session *s) {
  if (s->stalled)
    return InvalidState;
  return wait_for(s, boxlite_start_box(s->box, completed, s, &s->immediate));
}

int blood_boxlite_stop(Session *s) {
  if (s->stalled)
    return InvalidState;
  return wait_for(s, boxlite_stop_box(s->box, completed, s, &s->immediate));
}
