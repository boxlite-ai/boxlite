# Process logs

A box can stream the stdout and stderr of everything running in it — the main
command and every `exec` — to one consumer on the host, without anyone being
attached. Use it to ship a box's output to a log store. It is available in
the Rust library; the C, Go, Python, and Node SDKs do not expose it yet.

```rust
use boxlite::{LogEvent, LogOffset};
use tokio_stream::StreamExt;

let mut logs = litebox.stream_logs(Vec::new()).await?;
while let Some(event) = logs.next().await {
    match event? {
        LogEvent::Chunk { execution_id, source, output, offset, data } => { /* store */ }
        LogEvent::End { execution_id, .. } => { /* session drained */ }
    }
}
```

## How output reaches the stream

Each session's output goes through a pipe into a 1 MiB in-memory ring buffer
in the guest. Attach and the log stream are two independent readers of that
buffer: reading copies bytes rather than removing them, so the log stream never
takes a session's attach slot and an attached client never starves it.

```text
session pipe ─► ring buffer (1 MiB per session)
                   ├─► attach        (one client per session)
                   └─► log stream    (one per box, covers every session)
```

- **Chunks are raw bytes**, as the process wrote them, at most 1 KiB each. They
  are not split into lines; a line can span chunks and a chunk can hold many
  lines. Splitting is the consumer's job.
- **Offsets** count bytes per session and per stream (stdout and stderr each
  start at 0). A chunk's `offset` is where its first byte sits, so the position
  to resume from is `offset + data.len()` of the last chunk you stored. After
  `{offset: 0, data: "hello\n"}` and `{offset: 6, data: "world\n"}`, resume
  stdout at 12; resuming at 6 would resend `world\n`. Pass these positions in
  `stream_logs(vec![LogOffset { .. }])` after a reconnect, such as a consumer
  restart, to continue without duplicates.
- **Loss**: the guest never blocks a process to wait for the consumer. A
  consumer more than 1 MiB behind a session loses the oldest bytes; the next
  chunk's offset then jumps past the bytes you hold.
- **Finished execs** keep their output in the guest for 5 minutes, so a short
  disconnect still recovers it.
- **TTY sessions are skipped.** A terminal session's output is screen drawing,
  with stdout and stderr merged, not a log. Run a command without a TTY if you
  need its logs.
- **One stream per box.** A second `stream_logs` call fails with
  `AlreadyExists` until the first stream is dropped.

## The main command's last output

When the main command exits, the guest powers the VM off. With a log stream
connected, it first waits — up to 3 seconds — for the host to acknowledge the
main command's end, so output printed just before exit is not cut off. The
`LogStream` sends that acknowledgement on its own. Without a log stream, the
guest waits a fixed 500 ms.

## Not the same as `boxlite logs`

`boxlite logs` reads the VM's serial console (`console.log`): kernel and guest
agent diagnostics for debugging the box itself. Process output from your
commands is only available through attach and `stream_logs`.
