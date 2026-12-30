//! Share only an outstanding read. The caller's timeout cancels its own wait;
//! if the reader goes away, another waiter can finish the lookup.
use crate::ResultOf;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex},
};
use tokio::sync::OnceCell;

type Read<V> = Arc<OnceCell<ResultOf<V>>>;
pub(super) struct Flights<K, V>(Mutex<HashMap<K, (Read<V>, usize)>>);

impl<K, V> Default for Flights<K, V> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

struct Waiter<'a, K: Eq + Hash, V> {
    pending: &'a Flights<K, V>,
    key: K,
    read: Read<V>,
}

impl<K: Eq + Hash, V> Drop for Waiter<'_, K, V> {
    fn drop(&mut self) {
        let mut pending = self.pending.0.lock().unwrap();
        if let Some((read, waiters)) = pending.get_mut(&self.key)
            && Arc::ptr_eq(read, &self.read)
        {
            *waiters -= 1;
            if read.initialized() || *waiters == 0 {
                pending.remove(&self.key);
            }
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Flights<K, V> {
    pub async fn run(&self, key: K, read: impl Future<Output = ResultOf<V>>) -> ResultOf<V> {
        let cell = {
            let mut pending = self.0.lock().unwrap();
            let (cell, count) = pending.entry(key.clone()).or_default();
            *count += 1;
            cell.clone()
        };
        let waiter = Waiter {
            pending: self,
            key,
            read: cell,
        };
        waiter.read.get_or_init(|| read).await.clone()
    }
}

#[tokio::test]
async fn only_the_reader_prepares_the_lookup() {
    let pending = Flights::<_, u64>::default();
    let (send, receive) = tokio::sync::oneshot::channel();
    let mut reader = Box::pin(pending.run(("image", 1), async { Ok(receive.await.unwrap()) }));
    let mut follower = Box::pin(pending.run(("image", 1), async { panic!("duplicate lookup") }));
    assert!(futures::poll!(&mut reader).is_pending());
    assert!(futures::poll!(&mut follower).is_pending());
    send.send(7).unwrap();
    assert_eq!(reader.await.unwrap(), 7);
    // A completed read must not serve new callers, even before the follower resumes.
    assert_eq!(pending.run(("image", 1), async { Ok(8) }).await.unwrap(), 8);
    assert_eq!(follower.await.unwrap(), 7);
    assert!(pending.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_transfers_the_read_and_failure_does_not_survive_it() {
    let pending = Flights::<_, u64>::default();
    let mut first = Box::pin(pending.run(("box", 1), std::future::pending()));
    let mut follower = Box::pin(pending.run(("box", 1), async { Err(crate::UNAVAILABLE) }));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut follower).is_pending());
    assert_eq!(pending.run(("box", 2), async { Ok(2) }).await.unwrap(), 2);
    drop(first);
    assert_eq!(follower.await.unwrap_err().code, crate::UNAVAILABLE.code);
    assert_eq!(pending.run(("box", 1), async { Ok(3) }).await.unwrap(), 3);
    let mut cancelled = Box::pin(pending.run(("box", 3), std::future::pending()));
    assert!(futures::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    assert!(pending.0.lock().unwrap().is_empty());
}
