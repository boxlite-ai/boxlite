/**
 * BoxLite C SDK - synchronous non-interactive command execution tests.
 *
 * Unit-level (no VM): exercises synchronous argument validation and a forked
 * loopback REST server covering normal output, truncation flags,
 * error_message, HTTP 408, HTTP 201 Created, and capability disabled.
 */

#include "boxlite.h"

#include <arpa/inet.h>
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

typedef struct Route {
  const char *request_line;
  const char *status;
  const char *body;
} Route;

#define BOX_JSON                                                               \
  "{\"box_id\":\"b1\",\"name\":\"b1\",\"status\":\"Running\","                 \
  "\"created_at\":\"2026-01-01T00:00:00Z\","                                   \
  "\"updated_at\":\"2026-01-01T00:00:00Z\",\"pid\":1,"                         \
  "\"image\":\"alpine:3.19\",\"cpus\":1,\"memory_mib\":256}"

static const Route ENABLED_ROUTES[] = {
    {"GET /v1/boxes/b1 HTTP/1.1", "200 OK", BOX_JSON},
    {"GET /v1/config HTTP/1.1", "200 OK",
     "{\"capabilities\":{\"sync_exec_enabled\":true}}"},
    {"POST /v1/boxes/b1/exec HTTP/1.1", "200 OK",
     "{\"exit_code\":0,\"stdout\":\"hello\\n\",\"stderr\":\"\","
     "\"stdout_truncated\":false,\"stderr_truncated\":false,"
     "\"error_message\":null}"},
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
  seen->done = 1;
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
  assert(listener >= 0);

  struct sockaddr_in address = {0};
  address.sin_family = AF_INET;
  address.sin_addr.s_addr = htonl(0x7f000001U);
  address.sin_port = 0;
  assert(bind(listener, (struct sockaddr *)&address, sizeof(address)) == 0);
  assert(listen(listener, 4) == 0);

  socklen_t address_len = sizeof(address);
  assert(getsockname(listener, (struct sockaddr *)&address, &address_len) == 0);
  *port = ntohs(address.sin_port);

  pid_t child = fork();
  assert(child >= 0);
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
  assert(*done);
}

static CBoxliteRuntime *create_rest_runtime(uint16_t port) {
  char url[64];
  // NOLINTNEXTLINE(clang-analyzer-security.insecureAPI.DeprecatedOrUnsafeBufferHandling)
  int len = snprintf(url, sizeof(url), "http://127.0.0.1:%u", (unsigned)port);
  assert(len > 0 && (size_t)len < sizeof(url));

  CBoxliteError error = {0};
  CBoxliteRestOptions *rest = NULL;
  assert(boxlite_rest_options_new(url, &rest, &error) == Ok);
  assert(rest != NULL);

  CBoxliteRuntime *runtime = NULL;
  assert(boxlite_rest_runtime_new_with_options(rest, &runtime, &error) == Ok);
  assert(runtime != NULL);
  boxlite_rest_options_free(rest);
  boxlite_error_free(&error);
  return runtime;
}

static void test_argument_validation(CBoxHandle *box) {
  CBoxliteError error = {0};
  BoxliteCommand cmd = {.command = "echo"};

  // NULL handle
  assert(boxlite_box_exec_sync(NULL, &cmd, 0, on_sync_exec, NULL, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);

  // NULL cmd
  assert(boxlite_box_exec_sync(box, NULL, 0, on_sync_exec, NULL, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);

  // NULL cmd->command
  BoxliteCommand null_cmd = {.command = NULL};
  assert(boxlite_box_exec_sync(box, &null_cmd, 0, on_sync_exec, NULL, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);

  // NULL callback
  assert(boxlite_box_exec_sync(box, &cmd, 0, NULL, NULL, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);

  // tty != 0
  BoxliteCommand tty_cmd = {.command = "echo", .tty = 1};
  assert(boxlite_box_exec_sync(box, &tty_cmd, 0, on_sync_exec, NULL, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);

  // Out-of-bounds max_output_bytes
  assert(boxlite_box_exec_sync(box, &cmd, 512, on_sync_exec, NULL, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);

  assert(boxlite_box_exec_sync(box, &cmd, (size_t)11 * 1024 * 1024,
                               on_sync_exec, NULL, &error) == InvalidArgument);
  boxlite_error_free(&error);

  // Out-of-bounds timeout_secs
  BoxliteCommand bad_timeout = {.command = "echo", .timeout_secs = 301.0};
  assert(boxlite_box_exec_sync(box, &bad_timeout, 0, on_sync_exec, NULL,
                               &error) == InvalidArgument);
  boxlite_error_free(&error);

  // Simple API NULL checks
  CSyncExecResult *simple_res = NULL;
  assert(boxlite_simple_exec_sync(NULL, &cmd, 0, &simple_res, &error) ==
         InvalidArgument);
  boxlite_error_free(&error);
  assert(boxlite_simple_exec_sync((CBoxliteSimple *)0x1, &cmd, 0, NULL,
                                  &error) == InvalidArgument);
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
  assert(boxlite_get(runtime, "b1", on_box, &box_seen, &error) == Ok);
  drain_until_done(runtime, &box_seen.done);
  assert(box_seen.code == Ok);
  assert(box_seen.box != NULL);

  test_argument_validation(box_seen.box);

  // 1. Normal execution
  BoxliteCommand cmd = {.command = "echo", .timeout_secs = 5.0};
  SyncSeen seen1 = {0};
  assert(boxlite_box_exec_sync(box_seen.box, &cmd, 0, on_sync_exec, &seen1,
                               &error) == Ok);
  drain_until_done(runtime, &seen1.done);
  assert(seen1.code == Ok);
  assert(seen1.has_result == 1);
  assert(seen1.exit_code == 0);
  assert(strcmp(seen1.stdout_buf, "hello\n") == 0);
  assert(seen1.stdout_len == 6);
  assert(strcmp(seen1.stderr_buf, "") == 0);
  assert(seen1.stderr_len == 0);
  assert(!seen1.stdout_truncated);
  assert(!seen1.stderr_truncated);
  assert(!seen1.has_error_message);

  // 2. Truncated output + error_message
  SyncSeen seen2 = {0};
  assert(boxlite_box_exec_sync(box_seen.box, &cmd, 4096, on_sync_exec, &seen2,
                               &error) == Ok);
  drain_until_done(runtime, &seen2.done);
  assert(seen2.code == Ok);
  assert(seen2.has_result == 1);
  assert(seen2.exit_code == 7);
  assert(strcmp(seen2.stdout_buf, "part") == 0);
  assert(strcmp(seen2.stderr_buf, "warn") == 0);
  assert(seen2.stdout_truncated);
  assert(seen2.stderr_truncated);
  assert(seen2.has_error_message);
  assert(strcmp(seen2.error_message, "output truncated") == 0);

  // 3. HTTP 408 Request Timeout
  SyncSeen seen3 = {0};
  assert(boxlite_box_exec_sync(box_seen.box, &cmd, 0, on_sync_exec, &seen3,
                               &error) == Ok);
  drain_until_done(runtime, &seen3.done);
  assert(seen3.code == Internal);
  assert(!seen3.has_result);

  // 4. HTTP 201 Created (legacy server fallback rejected)
  SyncSeen seen4 = {0};
  assert(boxlite_box_exec_sync(box_seen.box, &cmd, 0, on_sync_exec, &seen4,
                               &error) == Ok);
  drain_until_done(runtime, &seen4.done);
  assert(seen4.code == Internal);
  assert(!seen4.has_result);
  assert(strstr(seen4.message, "201 Created") != NULL);

  boxlite_box_free(box_seen.box);
  boxlite_runtime_free(runtime);

  int status = 0;
  assert(waitpid(server, &status, 0) == server);
  assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void test_rest_capability_disabled(void) {
  uint16_t port = 0;
  pid_t server =
      start_server(DISABLED_ROUTES,
                   sizeof(DISABLED_ROUTES) / sizeof(DISABLED_ROUTES[0]), &port);

  CBoxliteRuntime *runtime = create_rest_runtime(port);
  CBoxliteError error = {0};

  BoxSeen box_seen = {0};
  assert(boxlite_get(runtime, "b1", on_box, &box_seen, &error) == Ok);
  drain_until_done(runtime, &box_seen.done);
  assert(box_seen.code == Ok);
  assert(box_seen.box != NULL);

  BoxliteCommand cmd = {.command = "echo"};
  SyncSeen seen = {0};
  assert(boxlite_box_exec_sync(box_seen.box, &cmd, 0, on_sync_exec, &seen,
                               &error) == Ok);
  drain_until_done(runtime, &seen.done);
  assert(seen.code == Unsupported);
  assert(!seen.has_result);

  boxlite_box_free(box_seen.box);
  boxlite_runtime_free(runtime);

  int status = 0;
  assert(waitpid(server, &status, 0) == server);
  assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void) {
  printf("Testing C SDK sync exec...\n");
  test_rest_enabled_flows();
  test_rest_capability_disabled();
  printf("All sync exec tests passed!\n");
  return 0;
}
