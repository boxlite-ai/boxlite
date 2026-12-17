-- SPDX-License-Identifier: AGPL-3.0-only
-- Copyright (c) 2026 BoxLite AI
--
-- Least-privilege writer and high-concurrency reader accounts for box_runtime.box_logs.
-- Isolated from `otel` database grants and the 8-concurrency `otel_openapi_reader` template.

REVOKE ALL FROM __BOX_LOGS_WRITER__;
REVOKE ALL ON *.* FROM __BOX_LOGS_WRITER__;
GRANT INSERT, SHOW COLUMNS ON box_runtime.box_logs TO __BOX_LOGS_WRITER__;

REVOKE ALL FROM __BOX_LOGS_READER__;
REVOKE ALL ON *.* FROM __BOX_LOGS_READER__;
CREATE SETTINGS PROFILE OR REPLACE __BOX_LOGS_READER_PROFILE__ SETTINGS
  readonly = 1 CONST,
  cancel_http_readonly_queries_on_client_close = 1 CONST,
  allow_ddl = 0 CONST,
  allow_introspection_functions = 0 CONST,
  max_execution_time = 15 CONST,
  max_result_rows = 10000 CONST,
  max_result_bytes = 10485760 CONST,
  max_rows_to_read = 5000000 CONST,
  max_bytes_to_read = 536870912 CONST,
  max_memory_usage = 536870912 CONST,
  max_memory_usage_for_user = 4294967296 CONST,
  max_threads = 2 CONST,
  max_concurrent_queries_for_user = 64 CONST,
  result_overflow_mode = 'throw' CONST,
  timeout_overflow_mode = 'throw' CONST,
  read_overflow_mode = 'throw' CONST,
  group_by_overflow_mode = 'throw' CONST,
  output_format_json_quote_64bit_integers = 1 CONST;
ALTER USER __BOX_LOGS_READER__ SETTINGS PROFILE __BOX_LOGS_READER_PROFILE__;
GRANT SELECT, SHOW COLUMNS ON box_runtime.box_logs TO __BOX_LOGS_READER__;
