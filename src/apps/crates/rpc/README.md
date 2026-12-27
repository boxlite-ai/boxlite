# Control-plane RPC

## Native dispatch

Reuse one `DispatchClient::authenticated` per destination. Supply the
registered private address and the expected DNS identity independently.
The [TLS layer](src/tls.rs) checks the chain and the single exact DNS
name. A Runner accepts `api.{env}.internal`. The API pins each outgoing
connection to `{runner_id}.runner.{env}.internal`. On incoming connections
the API checks that every registration, capacity event and image digest
belongs to the authenticated Runner.

Load the [deployment credentials](../../deploy/README.md#native-dispatch)
once with `MutualTls::load`. `Server::dispatch_on` authenticates each
connection before invoking its session factory. Handshakes share the RPC
timeout. A failed handshake closes only that connection. A session ends
when either credential expires. On the next call the client reconnects
and verifies both identities again. The caller reconciles interrupted
writes. The plaintext typed constructors accept only loopback addresses.

```text
API Pod ─── mTLS to Runner ID ───▶ Runner VM
        ◀── mTLS to API name ─────
```

## Prototype protocol

Use `Pool::new(Config::default())` once per caller and reuse the connection
returned by `pool.connection(addr).await`. The address must already belong
to the intended Runner and support the prototype protobuf format. The listener
is intended for trusted loopback tests. It does not authenticate network peers.

`Connection::create` registers a batch before submitting it. A single long poll
delivers ACKs and terminal events to the matching organisation, operation and
attempt. Results are returned in request order. Capacity events carried by an
ACK require separate ledger verification. Neither an ACK nor an HTTP timeout
establishes the outcome of a create. Query the original Runner with
`Method::GetResults` after checking the primary. Do not resubmit an uncertain
write on a new connection.

`Server::bind_with` creates independent queues per connection. Use
`Server::shutdown` to close the listener and `Pool::close` to release pending
calls and sockets. Run `make cp-test CRATE=cp-rpc` to exercise multiplexing,
mixed results, limits, cancellation and reconnects.

For failure recovery, call `connection.list_inventory(cursor, limit).await`
on the original Runner with a page size from 1 through 512. Start with
`None`. Reuse only the returned cursor on that same Runner incarnation.
The Runner keeps at most 1,024 opaque continuations in memory. Check the
Runner ID and host and stream epochs on every page. If a continuation was
evicted or the process restarted, discard the partial scan and start over.

Use `Connection::register` and `report_capacity` toward the API.
Toward a Runner use `create`, `get_results`, `exec`, `stop`, `control`
and `list_inventory`. The connection manages the events poll for create.
The query helper returns events in input order and rejects missing, duplicate
or unrelated attempts. Treat UNKNOWN and EXPIRED as unresolved.
See [the Runner example](../../runner/examples/runner.rs) for a complete session.
