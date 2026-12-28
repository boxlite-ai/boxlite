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
  boxlite_free_sync_exec_result(s->result);
  s->result = NULL;
  boxlite_error_free(&s->immediate);
  free(s->detail);
  s->detail = NULL;
}

void blood_boxlite_free(Session *s) {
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

const char *blood_boxlite_id(Session *s) { return s->id; }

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

static int rest_runtime(Session *s, const char *url, const char *key,
                        const char *prefix) {
  CBoxliteRestOptions *opts = NULL;
  CBoxliteCredential *credential = NULL;
  s->authenticated = key != NULL;
  int code = boxlite_rest_options_new(url, &opts, &s->immediate);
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

int blood_boxlite_create(Session *s, const char *image, const char *url,
                         const char *key, const char *prefix) {
  int code =
      url ? rest_runtime(s, url, key, prefix)
          : boxlite_runtime_new(NULL, NULL, 0, &s->runtime, &s->immediate);
  if (code != Ok)
    return code;
  CBoxliteOptions *opts = NULL;
  code = boxlite_options_new(image, &opts, &s->immediate);
  if (code != Ok)
    return code;
  boxlite_options_set_auto_delete_interval(opts, 1);
  code = boxlite_create_box(s->runtime, opts, created, s, &s->immediate);
  if (code != Ok)
    boxlite_options_free(opts);
  return wait_for(s, code);
}

typedef struct {
  uint64_t stdout_len, stderr_len;
  int32_t exit_code;
  uint8_t stdout_truncated, stderr_truncated;
} Output;

int blood_boxlite_exec(Session *s, const char *command, const uint64_t *args,
                       size_t count, double timeout, uint64_t limit,
                       Output *out) {
  if (s->stalled)
    return InvalidState;
  if (count > INT_MAX)
    return InvalidArgument;
  const char **argv = count ? calloc(count, sizeof(*argv)) : NULL;
  if (count && !argv)
    return ResourceExhausted;
  for (size_t i = 0; i < count; ++i)
    argv[i] = (const char *)(uintptr_t)args[i];
  BoxliteCommand cmd = {.command = command,
                        .args = argv,
                        .argc = (int)count,
                        .timeout_secs = timeout};
  int code =
      boxlite_box_exec_sync(s->box, &cmd, limit, executed, s, &s->immediate);
  free(argv);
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

int blood_boxlite_stop(Session *s) {
  if (s->stalled)
    return InvalidState;
  return wait_for(s, boxlite_stop_box(s->box, completed, s, &s->immediate));
}
