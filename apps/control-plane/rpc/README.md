# Control-plane RPC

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
