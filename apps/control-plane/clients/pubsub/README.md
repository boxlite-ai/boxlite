# Pub/Sub delivery

Use a dedicated HTTP pool and supply a project and batch limits to
`Client::new`. The client accepts a slice of messages carrying stable
business event IDs. It bounds the encoded request size, message count
and assembly time, then returns one publish result per input. No additional
wait is imposed to fill a batch. Persist unconfirmed events for redelivery.

Pull one bounded batch at a time. Call `ack(delivery)` after saving the
consumer effect. Call `retry(delivery)` on failure or leave it unacknowledged
for lease expiry. A duplicate must be deduplicated by event ID. Publication
does not confirm durable consumption, capacity accounting or startup.
Call `close().await` and drop the pool at exit.

Run `make cp-test CRATE=cp-pubsub` for injected batch failures and receipt
validation. Run `make cp-local-check CP_GROUP=pubsub` for the isolated Google
emulator with a random topic and subscription. The test requests redelivery
and acknowledges the repeated event. It never reads cloud credentials.
