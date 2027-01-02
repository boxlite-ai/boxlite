//! Each position already represents a contiguous prefix. Merge only while
//! the SQLite writer is busy. Never wait for a second ACK to arrive.
use super::*;
use tokio::sync::OnceCell;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Pending(Mutex<Weak<Batch>>);

struct Batch {
    prefix: Mutex<Prefix>,
    // When the transaction advances, all callers observe its previous cursor.
    committed: OnceCell<io::Result<Option<u64>>>,
}

struct Prefix {
    end: CapacityPosition,
    sealed: bool,
}

impl Pending {
    pub(super) fn fence(&self) {
        *self.0.lock().unwrap() = Weak::new();
    }

    fn join(&self, end: CapacityPosition) -> (Arc<Batch>, bool) {
        let mut pending = self.0.lock().unwrap();
        if let Some(batch) = pending.upgrade() {
            let mut prefix = batch.prefix.lock().unwrap();
            if !prefix.sealed
                && prefix.end.ledger_epoch == end.ledger_epoch
                && prefix.end.stream_epoch == end.stream_epoch
            {
                let extends = end.acked_seq > prefix.end.acked_seq;
                prefix.end.acked_seq = prefix.end.acked_seq.max(end.acked_seq);
                drop(prefix);
                return (batch, extends);
            }
        }
        let batch = Arc::new(Batch {
            prefix: Mutex::new(Prefix { end, sealed: false }),
            committed: OnceCell::new(),
        });
        *pending = Arc::downgrade(&batch);
        (batch, true)
    }

    pub(super) async fn apply(&self, db: &store::Store, end: CapacityPosition) -> io::Result<bool> {
        let (batch, extends) = self.join(end);
        // Cancellation of the first waiter releases the initializer. Another
        // waiter may retry the same cumulative ACK; position() is idempotent.
        let committed = batch
            .committed
            .get_or_init(|| async {
                let batch = batch.clone();
                db.run_kind(store::KindOfJob::Capacity, move |tx| {
                    let position = {
                        let mut prefix = batch.prefix.lock().unwrap();
                        prefix.sealed = true;
                        prefix.end
                    };
                    tx.ack_prefix(position)
                })
                .await
            })
            .await;
        match committed {
            Ok(before) => Ok(extends && before.is_some_and(|seq| end.acked_seq > seq)),
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        }
    }
}
