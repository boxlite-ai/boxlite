#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <boxlite.h>
#include <time.h>

// Withhold dispatch until the wait expires. The queue and callback are real.
static int advance_clock(clockid_t clock, struct timespec *time) {
  static time_t seconds;
  assert(clock == CLOCK_MONOTONIC);
  time->tv_sec = seconds;
  seconds += 901;
  return 0;
}

#define clock_gettime advance_clock
#define boxlite_runtime_drain(runtime, timeout, error) 0
#include "../bridge.c"
#undef boxlite_runtime_drain
#undef clock_gettime

static void late_completion(bool dispatch) {
  Session *s = blood_boxlite_new();
  assert(s);
  assert(rest_runtime(s, "http://127.0.0.1:1", NULL, NULL) == Ok);
  int submitted =
      boxlite_runtime_shutdown(s->runtime, 1, completed, s, &s->immediate);
  assert(submitted == Ok);
  assert(wait_for(s, submitted) == Internal);
  assert(s->stalled && !s->done);
  blood_boxlite_clear(s);
  Output out;
  assert(blood_boxlite_exec(s, "pwd", NULL, 0, NULL, NULL, NULL, 0, 1, 1024,
                            &out) == InvalidState);
  Resources resources;
  Metrics metrics;
  assert(blood_boxlite_info(s, &resources) == InvalidState);
  assert(blood_boxlite_metrics(s, &metrics) == InvalidState);
  assert(blood_boxlite_start(s) == InvalidState);
  assert(blood_boxlite_copy_in(s, "local", "/workspace/file") == InvalidState);
  assert(blood_boxlite_copy_out(s, "/workspace/file", "local") == InvalidState);
  assert(blood_boxlite_stop(s) == InvalidState);

  if (dispatch) {
    // The callback can still use its context right up to runtime destruction.
    assert(boxlite_runtime_drain(s->runtime, 1000, &s->immediate) == 1);
    assert(s->done && s->stalled);
    assert(blood_boxlite_copy_out(s, "/workspace/file", "local") ==
           InvalidState);
    assert(blood_boxlite_stop(s) == InvalidState);
  }
  blood_boxlite_free(s);
}

int main(void) {
  late_completion(true);
  late_completion(false);
  return 0;
}
