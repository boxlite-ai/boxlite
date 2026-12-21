# Generation-pinned GCS streams

Create one HTTP pool for the GCS JSON API and pass it to `Client::new`
with the bucket. Feed `upload` an asynchronous reader and a generation
precondition. Zero creates only when absent. A positive value replaces
exactly the matching generation. The request streams in 64 KiB chunks.
On a lost response or checksum mismatch use `head` to inspect the current
generation before deciding whether to retry with the original precondition.

Keep the returned generation and CRC32C. Pass both to `download` with a
fresh temporary writer. Publish the file only after verification. Discard
partial files on interruption or checksum failure. Close the client at exit.

Run `make cp-test CRATE=cp-storage` for the local JSON protocol server.
It verifies stream content, URL encoding, preconditions, checksums and
interrupted transfers. It does not model cloud IAM, encryption, retention,
resumable upload sessions or the managed service's version lifecycle.
