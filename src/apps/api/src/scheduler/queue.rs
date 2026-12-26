use crate::{
    CONFLICT, ResultOf, UNAVAILABLE,
    store::operation::{Operation, OperationStore},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const BATCH: usize = 128;

struct Read {
    id: String,
    reply: oneshot::Sender<ResultOf<Operation>>,
}

/// Collect only the local HTTP waiters that woke for a capacity change or
/// retry. An idle Pod never reads the queue, and the first waiter need not
/// wait for a batch to fill.
pub(super) struct QueueReader(mpsc::Sender<Read>);

impl QueueReader {
    pub fn new(store: OperationStore, tasks: &TaskTracker, stop: CancellationToken) -> Self {
        let (tx, mut rx) = mpsc::channel::<Read>(BATCH);
        tasks.spawn(async move {
            let mut batch = Vec::with_capacity(BATCH);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    n = rx.recv_many(&mut batch, BATCH) => if n == 0 { break },
                }
                batch.retain(|r| !r.reply.is_closed());
                if batch.is_empty() {
                    continue;
                }
                let ids = batch.iter().map(|r| r.id.as_str());
                match store.waiters(ids).await {
                    Ok(rows) => {
                        for (read, row) in batch.drain(..).zip(rows) {
                            let _ = read.reply.send(row);
                        }
                    }
                    Err(error) => {
                        for read in batch.drain(..) {
                            let _ = read.reply.send(Err(error));
                        }
                    }
                }
            }
        });
        Self(tx)
    }

    pub async fn check(&self, expected: &Operation) -> ResultOf<Option<Operation>> {
        let (reply, rx) = oneshot::channel();
        self.0
            .send(Read {
                id: expected.id.clone(),
                reply,
            })
            .await
            .map_err(|_| UNAVAILABLE)?;
        let saved = rx.await.map_err(|_| UNAVAILABLE)??;
        if saved.id != expected.id || saved.pod != expected.pod || saved.box_id != expected.box_id {
            return Err(CONFLICT);
        }
        // Only the exact waiting revision can proceed to selection. The
        // operation script checks it again when removing the queue position.
        Ok((saved != *expected).then_some(saved))
    }
}
