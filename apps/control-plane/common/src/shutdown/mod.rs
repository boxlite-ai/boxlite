//! Admission and shutdown use the same watch lock. Once shutdown starts,
//! every request is either counted or refused, even with concurrent callers.
use crate::{
    error::{Error, Kind},
    health::Health,
};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Shutdown {
    health: Health,
    limit: usize,
}

#[must_use = "keep alive until the operation or stream has finished"]
#[derive(Debug)]
pub struct InFlight(Health);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.0.send_modify(|s| {
            s.active -= 1;
            s.stopped = s.closing && s.active == 0;
        });
    }
}

/// Number of operations still requiring cancellation or durable handoff.
#[derive(Debug, PartialEq, Eq)]
pub struct Pending(pub usize);

impl Shutdown {
    pub fn new(limit: usize) -> Self {
        Self {
            health: Health::default(),
            limit,
        }
    }

    pub fn health(&self) -> Health {
        self.health.clone()
    }

    pub fn try_enter(&self) -> Result<InFlight, Error> {
        let admitted = self.health.0.send_if_modified(|s| {
            if !s.ready || s.active >= self.limit {
                return false;
            }
            s.active += 1;
            true
        });
        if admitted {
            Ok(InFlight(self.health()))
        } else {
            Err(Error::new(Kind::Rejected, "admission unavailable"))
        }
    }

    pub fn cancel(&self) {
        self.health.0.send_modify(|s| {
            s.ready = false;
            s.closing = true;
            s.stopped = s.active == 0;
        });
    }

    pub async fn cancelled(&self) {
        let mut rx = self.health.0.subscribe();
        let _closed = rx.wait_for(|s| s.closing).await;
    }

    /// Stop accepting first. The caller owns cleanup and must preserve any
    /// unresolved writes reported at the deadline.
    pub async fn drain(&self, timeout: Duration) -> Result<(), Pending> {
        self.cancel();
        let mut rx = self.health.0.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|s| s.stopped)).await;
        match rx.borrow().active {
            0 => Ok(()),
            n => Err(Pending(n)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn deadline_keeps_pending_evidence_and_never_reopens() {
        let service = Shutdown::new(1);
        let health = service.health();
        assert!(service.try_enter().is_err());
        health.set_ready(true);
        let guard = service.try_enter().unwrap();
        assert_eq!(service.try_enter().unwrap_err().kind(), Kind::Rejected);
        assert_eq!(service.drain(Duration::from_secs(5)).await, Err(Pending(1)));
        assert!(health.is_live());
        health.set_ready(true);
        assert!(!health.is_ready());
        assert!(service.try_enter().is_err());
        drop(guard);
        assert!(!health.is_live());
        service.cancelled().await;
        service.drain(Duration::ZERO).await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_wakes_workers_before_drain_finishes() {
        let service = Shutdown::new(2);
        service.health().set_ready(true);
        let guard = service.try_enter().unwrap();
        let worker = service.clone();
        let task = tokio::spawn(async move {
            worker.cancelled().await;
            assert!(worker.try_enter().is_err());
            drop(guard);
        });
        service.drain(Duration::from_secs(2)).await.unwrap();
        task.await.unwrap();
        assert!(!service.health().is_live());
    }
}
