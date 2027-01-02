/**
 * BoxLite C SDK - synchronous non-interactive command execution tests.
 *
 * Unit-level (no VM): exercises synchronous argument validation and a forked
 * loopback REST server covering normal output, truncation flags,
 * error_message, HTTP 408, HTTP 201 Created, and capability disabled.
 */

#include "boxlite.h"

#include <arpa/inet.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static void check_failed(const char *file, int line, const char *expr) {
  char line_buf[32];
  size_t pos = sizeof(line_buf) - 1;
  line_buf[pos] = '\0';
  unsigned int n = line > 0 ? (unsigned int)line : 0U;
  do {
    line_buf[--pos] = (char)('0' + (n % 10U));
    n /= 10U;
  } while (n > 0U && pos > 0);
  fputs("CHECK failed at ", stderr);
  fputs(file, stderr);
  fputc(':', stderr);
  fputs(&line_buf[pos], stderr);
  fputs(": ", stderr);
  fputs(expr, stderr);
  fputc('\n', stderr);
  abort();
}

#define CHECK(cond)                                                            \
  do {                                                                         \
    if (!(cond)) {                                                             \
      check_failed(__FILE__, __LINE__, #cond);                                 \
    }                                                                          \
  } while (0)

typedef struct Route {
  const char *request_line;
  const char *status;
  const char *body;
  const char *must_contain[8];
} Route;

#define BOX_JSON                                                               \
  "{\"box_id\":\"b1\",\"name\":\"b1\",\"status\":\"Running\","                 \
  "\"created_at\":\"2026-01-01T00:00:00Z\","                                   \
  "\"updated_at\":\"2026-01-01T00:00:00Z\",\"pid\":1,"                         \
  "\"image\":\"alpine:3.19\",\"cpus\":1,\"memory_mib\":256}"

static const Route ENABLED_ROUTES[] = {
    {"GET /v1/boxes/b1 HTTP/1.1", "200 OK", BOX_JSON},
    {"GET /v1/config HTTP/1.1",
     "200 OK",
     "{\"capabilities\":{\"sync_exec_enabled\":true,\"exec_user_enabled\":true}"
     "}",
     {NULL}},
    {"GET /v1/config HTTP/1.1",
     "200 OK",
     "{\"capabilities\":{\"sync_exec_enabled\":true,\"exec_user_enabled\":true}"
     "}",
     {NULL}},
    {"POST /v1/boxes/b1/exec HTTP/1.1",
     "200 OK",
     "{\"exit_code\":0,\"stdout\":\"hello\\n\",\"stderr\":\"\","
     "\"stdout_truncated\":false,\"stderr_truncated\":false,"
     "\"error_message\":null}",
     {"\"sync\":true", "\"command\":\"echo\"", "\"args\":[\"hi\"]",
      "\"env\":{\"FOO\":\"bar\"}", "\"working_dir\":\"/workspace\"",
      "\"user\":\"alice\"", "\"timeout_seconds\":5.0",
      "\"max_output_bytes\":2048"}},
    {"POST /v1/boxes/b1/exec HTTP/1.1", "200 OK",
     "{\"exit_code\":7,\"stdout\":\"part\",\"stderr\":\"warn\","
     "\"stdout_truncated\":true,\"stderr_truncated\":true,"
     "\"error_message\":\"output truncated\"}"},
    {"POST /v1/boxes/b1/exec HTTP/1.1", "408 Request Timeout",
     "{\"error\":{\"message\":\"command timed out\","
     "\"type\":\"TimeoutError\",\"code\":\"timeout\"}}"},
    {"POST /v1/boxes/b1/exec HTTP/1.1", "201 Created",
     "{\"execution_id\":\"exec-201\"}"},
};

static const Route DISABLED_ROUTES[] = {
    {"GET /v1/boxes/b1 HTTP/1.1", "200 OK", BOX_JSON},
    {"GET /v1/config HTTP/1.1", "200 OK",
     "{\"capabilities\":{\"sync_exec_enabled\":false}}"},
};

static const char NOT_FOUND_BODY[] =
    "{\"error\":{\"message\":\"unexpected request\",\"type\":\"NotFoundError\","
    "\"code\":\"not_found\"}}";

typedef struct SyncSeen {
  int done;
  BoxliteErrorCode code;
  char message[256];
  int has_result;
  int exit_code;
  char stdout_buf[128];
  size_t stdout_len;
  char stderr_buf[128];
  size_t stderr_len;
  bool stdout_truncated;
  bool stderr_truncated;
  int has_error_message;
  char error_message[128];
} SyncSeen;

typedef struct BoxSeen {
  int done;
  BoxliteErrorCode code;
  CBoxHandle *box;
} BoxSeen;

static void copy_str(char *dst, size_t cap, const char *src) {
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

static void on_box(CBoxHandle *box, CBoxliteError *error, void *user_data) {
  BoxSeen *seen = user_data;
  seen->code = error->code;
  seen->box = box;
  seen->done = 1;
}

static void on_sync_exec(CSyncExecResult *result, CBoxliteError *error,
                         void *user_data) {
  SyncSeen *seen = user_data;
  seen->code = error->code;
  copy_str(seen->message, sizeof(seen->message), error->message);
  if (result != NULL) {
    seen->has_result = 1;
    seen->exit_code = result->exit_code;
    copy_str(seen->stdout_buf, sizeof(seen->stdout_buf), result->stdout_text);
    seen->stdout_len = result->stdout_len;
    copy_str(seen->stderr_buf, sizeof(seen->stderr_buf), result->stderr_text);
    seen->stderr_len = result->stderr_len;
    seen->stdout_truncated = result->stdout_truncated;
    seen->stderr_truncated = result->stderr_truncated;
    if (result->error_message != NULL) {
      seen->has_error_message = 1;
      copy_str(seen->error_message, sizeof(seen->error_message),
               result->error_message);
    }
    boxlite_free_sync_exec_result(result);
  }
  seen->done++;
}

static void write_all(int fd, const char *data, size_t len) {
  while (len > 0) {
    ssize_t written = write(fd, data, len);
    if (written <= 0) {
      _exit(10);
    }
    data += written;
    len -= (size_t)written;
  }
}

static int serve_one(int listener, const Route *route) {
  int client = accept(listener, NULL, NULL);
  if (client < 0) {
    _exit(11);
  }

  char request[4096] = {0};
  size_t used = 0;
  while (used < sizeof(request) - 1 && strstr(request, "\r\n\r\n") == NULL) {
    ssize_t got = read(client, request + used, sizeof(request) - 1 - used);
    if (got <= 0) {
      close(client);
      _exit(12);
    }
    used += (size_t)got;
  }

  char *length_header = strstr(request, "content-length:");
  if (length_header != NULL) {
    size_t length = (size_t)strtoul(length_header + 15, NULL, 10);
    char *body_start = strstr(request, "\r\n\r\n");
    if (body_start != NULL) {
      size_t have = used - (size_t)(body_start + 4 - request);
      while (have < length && used < sizeof(request) - 1) {
        ssize_t got = read(client, request + used, sizeof(request) - 1 - used);
        if (got <= 0) {
          break;
        }
        used += (size_t)got;
        have += (size_t)got;
      }
    }
  }

  size_t line_len = strlen(route->request_line);
  int matched = strncmp(request, route->request_line, line_len) == 0 &&
                strncmp(request + line_len, "\r\n", 2) == 0;
  if (matched) {
    char *body_start = strstr(request, "\r\n\r\n");
    const char *req_body = body_start != NULL ? body_start + 4 : "";
    for (size_t i = 0; i < 8 && route->must_contain[i] != NULL; i++) {
      if (strstr(req_body, route->must_contain[i]) == NULL) {
        fputs("Route ", stderr);
        fputs(route->request_line, stderr);
        fputs(" missing expected substring: ", stderr);
        fputs(route->must_contain[i], stderr);
        fputs("\nBody: ", stderr);
        fputs(req_body, stderr);
        fputc('\n', stderr);
        matched = 0;
      }
    }
  }
  const char *status = matched ? route->status : "404 Not Found";
  const char *body = matched ? route->body : NOT_FOUND_BODY;

  char header[256];
  // NOLINTNEXTLINE(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
  int header_len = snprintf(header, sizeof(header),
                            "HTTP/1.1 %s\r\n"
                            "Content-Type: application/json\r\n"
                            "Content-Length: %lu\r\n"
                            "Connection: close\r\n\r\n",
                            status, (unsigned long)strlen(body));
  if (header_len <= 0 || (size_t)header_len >= sizeof(header)) {
    close(client);
    _exit(14);
  }
  write_all(client, header, (size_t)header_len);
  write_all(client, body, strlen(body));
  shutdown(client, SHUT_WR);
  while (used < sizeof(request) - 1) {
    ssize_t got = read(client, request + used, sizeof(request) - 1 - used);
    if (got <= 0) {
      break;
    }
    used += (size_t)got;
  }
  close(client);
  return matched ? 1 : 0;
}

static pid_t start_server(const Route *routes, size_t count, uint16_t *port) {
  int listener = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(listener >= 0);

  struct sockaddr_in address = {0};
  address.sin_family = AF_INET;
  address.sin_addr.s_addr = htonl(0x7f000001U);
  address.sin_port = 0;
  CHECK(bind(listener, (struct sockaddr *)&address, sizeof(address)) == 0);
  CHECK(listen(listener, 4) == 0);

  socklen_t address_len = sizeof(address);
  CHECK(getsockname(listener, (struct sockaddr *)&address, &address_len) == 0);
  *port = ntohs(address.sin_port);

  pid_t child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    alarm(15);
    int all_matched = 1;
    for (size_t idx = 0; idx < count; idx++) {
      if (!serve_one(listener, &routes[idx])) {
        all_matched = 0;
      }
    }
    close(listener);
    _exit(all_matched ? 0 : 20);
  }

  close(listener);
  return child;
}

static void drain_until_done(CBoxliteRuntime *runtime, const int *done) {
  for (int attempt = 0; attempt < 20 && !*done; attempt++) {
    CBoxliteError error = {0};
    int dispatched = boxlite_runtime_drain(runtime, 500, &error);
    if (dispatched < 0) {
      boxlite_error_free(&error);
      break;
    }
  }
  CHECK(*done);
}

static CBoxliteRuntime *create_rest_runtime(uint16_t port) {
  char url[64];
  // NOLINTNEXTLINE(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
  int len = snprintf(url, sizeof(url), "http://127.0.0.1:%u", (unsigned)port);
  CHECK(len > 0 && (size_t)len < sizeof(url));

  CBoxliteError error = {0};
  CBoxliteRestOptions *rest = NULL;
  CHECK(boxlite_rest_options_new(url, &rest, &error) == Ok);
  CHECK(rest != NULL);

  CBoxliteRuntime *runtime = NULL;
  CHECK(boxlite_rest_runtime_new_with_options(rest, &runtime, &error) == Ok);
  CHECK(runtime != NULL);
  boxlite_rest_options_free(rest);
  boxlite_error_free(&error);
  return runtime;
}

static const CExecOptions SYNC = {.sync = 1};

static void expect_exec_rejected(CBoxHandle *box, const BoxliteCommand *cmd,
                                 const CExecOptions *options,
                                 BoxliteErrorCode expected) {
  CBoxliteError error = {0};
  CExecutionHandle *execution = NULL;
  CHECK(boxlite_box_exec_with_options(box, cmd, options, &execution, &error) ==
        expected);
  CHECK(execution == NULL);
  boxlite_error_free(&error);
}

static CExecutionHandle *start_sync(CBoxHandle *box, const BoxliteCommand *cmd,
                                    const CExecOptions *options) {
  CBoxliteError error = {0};
  CExecutionHandle *execution = NULL;
  CHECK(boxlite_box_exec_with_options(box, cmd, options, &execution, &error) ==
        Ok);
  CHECK(execution != NULL);
  return execution;
}

// Registers the callback, then frees the handle without waiting for the reply.
static void run_sync(CBoxHandle *box, const BoxliteCommand *cmd,
                     const CExecOptions *options, SyncSeen *seen) {
  CBoxliteError error = {0};
  CExecutionHandle *execution = start_sync(box, cmd, options);
  CHECK(boxlite_execution_on_result(execution, on_sync_exec, seen, &error) ==
        Ok);
  boxlite_execution_free(execution);
}

static void test_argument_validation(CBoxHandle *box) {
  const size_t mib = (size_t)1024 * 1024;
  const BoxliteCommand echo = {.command = "echo"};
  expect_exec_rejected(NULL, &echo, &SYNC, InvalidArgument);
  expect_exec_rejected(box, NULL, &SYNC, InvalidArgument);

  const struct {
    BoxliteCommand cmd;
    CExecOptions options;
  } rejected[] = {
      {{.command = NULL}, {.sync = 1}},
      {{.command = "echo", .tty = 1}, {.sync = 1}},
      {{.command = "echo", .timeout_secs = 301.0}, {.sync = 1}},
      {{.command = "echo"}, {.sync = 1, .max_output_bytes = 512}},
      {{.command = "echo"}, {.sync = 1, .max_output_bytes = 11 * mib}},
      // The limit has no meaning without sync.
      {{.command = "echo"}, {.max_output_bytes = 4096}},
  };
  for (size_t i = 0; i < sizeof(rejected) / sizeof(rejected[0]); i++) {
    expect_exec_rejected(box, &rejected[i].cmd, &rejected[i].options,
                         InvalidArgument);
  }

  CBoxliteError error = {0};
  CHECK(boxlite_execution_on_result(NULL, on_sync_exec, NULL, &error) ==
        InvalidArgument);
  boxlite_error_free(&error);

  boxlite_free_sync_exec_result(NULL);
}

static void test_rest_enabled_flows(void) {
  uint16_t port = 0;
  pid_t server =
      start_server(ENABLED_ROUTES,
                   sizeof(ENABLED_ROUTES) / sizeof(ENABLED_ROUTES[0]), &port);

  CBoxliteRuntime *runtime = create_rest_runtime(port);
  CBoxliteError error = {0};

  BoxSeen box_seen = {0};
  CHECK(boxlite_get(runtime, "b1", on_box, &box_seen, &error) == Ok);
  drain_until_done(runtime, &box_seen.done);
  CHECK(box_seen.code == Ok);
  CHECK(box_seen.box != NULL);

  test_argument_validation(box_seen.box);

  // 1. Normal execution with options (verified against request JSON body)
  const char *args1[] = {"hi"};
  const char *env1[] = {"FOO", "bar"};
  BoxliteCommand cmd1 = {
      .command = "echo",
      .args = args1,
      .argc = 1,
      .env_pairs = env1,
      .env_count = 2,
      .workdir = "/workspace",
      .user = "alice",
      .timeout_secs = 5.0,
  };
  const CExecOptions options1 = {.sync = 1, .max_output_bytes = 2048};
  SyncSeen seen1 = {0};
  run_sync(box_seen.box, &cmd1, &options1, &seen1);
  drain_until_done(runtime, &seen1.done);
  CHECK(seen1.code == Ok);
  CHECK(seen1.has_result == 1);
  CHECK(seen1.exit_code == 0);
  CHECK(strcmp(seen1.stdout_buf, "hello\n") == 0);
  CHECK(seen1.stdout_len == 6);
  CHECK(strcmp(seen1.stderr_buf, "") == 0);
  CHECK(seen1.stderr_len == 0);
  CHECK(!seen1.stdout_truncated);
  CHECK(!seen1.stderr_truncated);
  CHECK(!seen1.has_error_message);

  BoxliteCommand cmd = {.command = "echo", .timeout_secs = 5.0};

  // 2. Truncated output + error_message, registered after the reply arrives
  SyncSeen seen2 = {0};
  CExecutionHandle *late = start_sync(box_seen.box, &cmd, &SYNC);
  CHECK(boxlite_execution_id(late) == NULL);
  CHECK(poll(NULL, 0, 500) == 0);
  CHECK(boxlite_execution_on_result(late, on_sync_exec, &seen2, &error) == Ok);
  CHECK(boxlite_execution_on_result(late, on_sync_exec, &seen2, &error) ==
        InvalidState);
  boxlite_error_free(&error);
  drain_until_done(runtime, &seen2.done);
  CHECK(seen2.code == Ok);
  CHECK(seen2.has_result == 1);
  CHECK(seen2.exit_code == 7);
  CHECK(strcmp(seen2.stdout_buf, "part") == 0);
  CHECK(strcmp(seen2.stderr_buf, "warn") == 0);
  CHECK(seen2.stdout_truncated);
  CHECK(seen2.stderr_truncated);
  CHECK(seen2.has_error_message);
  CHECK(strcmp(seen2.error_message, "output truncated") == 0);
  boxlite_execution_free(late);

  // 3. HTTP 408 Request Timeout
  SyncSeen seen3 = {0};
  run_sync(box_seen.box, &cmd, &SYNC, &seen3);
  drain_until_done(runtime, &seen3.done);
  CHECK(seen3.code == Internal);
  CHECK(!seen3.has_result);

  // 4. HTTP 201 Created (legacy server fallback rejected)
  SyncSeen seen4 = {0};
  run_sync(box_seen.box, &cmd, &SYNC, &seen4);
  drain_until_done(runtime, &seen4.done);
  CHECK(seen4.code == Internal);
  CHECK(!seen4.has_result);
  CHECK(strstr(seen4.message, "201 Created") != NULL);

  // Each callback fires once, whenever it was registered or freed.
  CHECK(boxlite_runtime_drain(runtime, 200, &error) == 0);
  CHECK(seen1.done == 1 && seen2.done == 1 && seen3.done == 1 &&
        seen4.done == 1);

  boxlite_box_free(box_seen.box);
  boxlite_runtime_free(runtime);

  int status = 0;
  CHECK(waitpid(server, &status, 0) == server);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void test_rest_capability_disabled(void) {
  uint16_t port = 0;
  pid_t server =
      start_server(DISABLED_ROUTES,
                   sizeof(DISABLED_ROUTES) / sizeof(DISABLED_ROUTES[0]), &port);

  CBoxliteRuntime *runtime = create_rest_runtime(port);
  CBoxliteError error = {0};

  BoxSeen box_seen = {0};
  CHECK(boxlite_get(runtime, "b1", on_box, &box_seen, &error) == Ok);
  drain_until_done(runtime, &box_seen.done);
  CHECK(box_seen.code == Ok);
  CHECK(box_seen.box != NULL);

  BoxliteCommand cmd = {.command = "echo"};
  SyncSeen seen = {0};
  run_sync(box_seen.box, &cmd, &SYNC, &seen);
  drain_until_done(runtime, &seen.done);
  CHECK(seen.code == Unsupported);
  CHECK(!seen.has_result);

  boxlite_box_free(box_seen.box);
  boxlite_runtime_free(runtime);

  int status = 0;
  CHECK(waitpid(server, &status, 0) == server);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void test_rest_stopped_runtime(void) {
  int listener = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(listener >= 0);

  struct sockaddr_in address = {0};
  address.sin_family = AF_INET;
  address.sin_addr.s_addr = htonl(0x7f000001U);
  address.sin_port = 0;
  CHECK(bind(listener, (struct sockaddr *)&address, sizeof(address)) == 0);
  CHECK(listen(listener, 4) == 0);

  socklen_t address_len = sizeof(address);
  CHECK(getsockname(listener, (struct sockaddr *)&address, &address_len) == 0);
  uint16_t port = ntohs(address.sin_port);

  pid_t server = fork();
  CHECK(server >= 0);
  if (server == 0) {
    alarm(15);
    Route get_box = {"GET /v1/boxes/b1 HTTP/1.1", "200 OK", BOX_JSON, {NULL}};
    if (!serve_one(listener, &get_box)) {
      close(listener);
      _exit(20);
    }
    struct pollfd pfd = {.fd = listener, .events = POLLIN};
    int ready = poll(&pfd, 1, 200);
    close(listener);
    // Any incoming connection after runtime_free means a POST was attempted.
    _exit(ready == 0 ? 0 : 21);
  }
  close(listener);

  CBoxliteRuntime *runtime = create_rest_runtime(port);
  CBoxliteError error = {0};

  BoxSeen box_seen = {0};
  CHECK(boxlite_get(runtime, "b1", on_box, &box_seen, &error) == Ok);
  drain_until_done(runtime, &box_seen.done);
  CHECK(box_seen.code == Ok);
  CHECK(box_seen.box != NULL);

  boxlite_runtime_free(runtime);

  BoxliteCommand cmd = {.command = "echo"};
  expect_exec_rejected(box_seen.box, &cmd, &SYNC, Stopped);
  boxlite_box_free(box_seen.box);

  int status = 0;
  CHECK(waitpid(server, &status, 0) == server);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void) {
  printf("Testing C SDK sync exec...\n");
  test_rest_enabled_flows();
  test_rest_capability_disabled();
  test_rest_stopped_runtime();
  printf("All sync exec tests passed!\n");
  return 0;
}
