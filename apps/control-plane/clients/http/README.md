# Shared outbound HTTP

Use `Client::local("http://127.0.0.1:PORT", config)` for loopback. Inject a
cached bearer-token provider with `Client::authenticated` for HTTPS services.
A client owns one origin and one pool. Clone the client for shared admission
and call `with_telemetry` before cloning to instrument all users.

Pass one string per path segment. Use `get` for ordinary reads or `send`
with a method, path, query, optional body and telemetry stage. The default
connect, request, idle and drain budgets are 3, 15, 60 and 20 seconds.
Requests above the configured concurrency fail immediately. Read response
chunks until EOF, or drop the response to cancel. JSON envelopes have a
16 MiB limit. There are no automatic retries, redirects or ambient proxies.

After an ambiguous write, consult durable state before another attempt.
Call `close().await` to stop all clones and drain pending responses. Drop
the clones to release the connection pool. Run `make cp-test CRATE=cp-http`
for loopback pool, admission, timeout and cancellation checks.
