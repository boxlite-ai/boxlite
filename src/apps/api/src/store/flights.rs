//! Share only work that can safely restart. Cancellation drops one wait;
//! if the owner goes away, another waiter runs its own future for this key.
use crate::ResultOf;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex},
};
use tokio::sync::OnceCell;

type Flight<V> = Arc<OnceCell<ResultOf<V>>>;
pub(super) struct Flights<K, V>(Mutex<HashMap<K, (Flight<V>, usize)>>);

impl<K, V> Default for Flights<K, V> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

struct Waiter<'a, K: Eq + Hash, V> {
    pending: &'a Flights<K, V>,
    key: K,
    flight: Flight<V>,
}

impl<K: Eq + Hash, V> Drop for Waiter<'_, K, V> {
    fn drop(&mut self) {
        let mut pending = self.pending.0.lock().unwrap();
        if let Some((flight, waiters)) = pending.get_mut(&self.key)
            && Arc::ptr_eq(flight, &self.flight)
        {
            *waiters -= 1;
            if flight.initialized() || *waiters == 0 {
                pending.remove(&self.key);
            }
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Flights<K, V> {
    pub async fn run(&self, key: K, work: impl Future<Output = ResultOf<V>>) -> ResultOf<V> {
        let cell = {
            let mut pending = self.0.lock().unwrap();
            let (cell, count) = pending.entry(key.clone()).or_default();
            *count += 1;
            cell.clone()
        };
        let waiter = Waiter {
            pending: self,
            key,
            flight: cell,
        };
        waiter.flight.get_or_init(|| work).await.clone()
    }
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
