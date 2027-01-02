use super::Pending;
use crate::next::{
    CapacityPosition, ControlState, Resources,
    store::Store,
    tests::{cfg, create},
};
use rusqlite::Connection;
use std::{sync::mpsc, time::Duration};
use tempfile::TempDir;
use tokio::sync::oneshot;

async fn journal(dir: &TempDir, count: usize) -> (Store, CapacityPosition, Connection) {
    let cfg = cfg(dir);
    let db = Store::open(&cfg, true).await.unwrap();
    let position = CapacityPosition {
        stream_epoch: db.stats().stream_epoch,
        ledger_epoch: 8,
        acked_seq: 1,
    };
    db.run(false, move |tx| {
        tx.register("process", "region")?;
        tx.position(position.ledger_epoch, None)?;
        for n in 0..count {
            tx.event(&create(&n.to_string()), Resources::default(), true)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let observer = Connection::open(&cfg.journal).unwrap();
    observer
        .execute_batch(
            "CREATE TABLE advances(seq INTEGER);
             CREATE TRIGGER log_ack AFTER UPDATE OF acked_seq ON host_meta
             BEGIN INSERT INTO advances VALUES(NEW.acked_seq); END;",
        )
        .unwrap();
    (db, position, observer)
}

// Block the writer before enqueue, then poll all callers once. This makes
// contention deterministic without depending on SQLite or Tokio timing.
async fn pause(db: &Store) -> mpsc::Sender<()> {
    let (entered, waiting) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let mut job = std::pin::pin!(db.run(false, move |_| {
        entered.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(())
    }));
    assert!(futures::poll!(&mut job).is_pending());
    waiting.await.unwrap();
    release
}

fn advances(db: &Connection) -> Vec<u64> {
    db.prepare("SELECT seq FROM advances ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test]
async fn busy_writer_coalesces_contiguous_acks_and_restarts_at_committed_cursor() {
    let dir = TempDir::new().unwrap();
    let (db, position, observer) = journal(&dir, 129).await;
    let acks = Pending::default();
    let gate = pause(&db).await;
    let requests = (1..=128).flat_map(|acked_seq| [acked_seq, acked_seq, 1]);
    let mut joined = futures::future::join_all(requests.map(|acked_seq| {
        acks.apply(
            &db,
            CapacityPosition {
                acked_seq,
                ..position
            },
        )
    }));
    assert!(futures::poll!(&mut joined).is_pending());
    assert_eq!(db.stats().acked_seq, 0);
    assert!(advances(&observer).is_empty());
    gate.send(()).unwrap();
    for (n, reply) in joined.await.into_iter().enumerate() {
        assert_eq!(reply.unwrap(), n % 3 == 0);
    }
    assert_eq!(advances(&observer), [128]);
    assert_eq!(db.stats().acked_seq, 128);
    drop(db);
    let reopened = Store::open(&cfg(&dir), false).await.unwrap();
    assert_eq!(reopened.stats().acked_seq, 128);
    assert_eq!(reopened.stats().event_seq, 129);
    assert_eq!(reopened.stats().fault, None);
}

#[tokio::test]
async fn fence_preserves_control_and_ledger_order_while_writer_is_busy() {
    let dir = TempDir::new().unwrap();
    let (db, position, observer) = journal(&dir, 4).await;
    let acks = Pending::default();
    let gate = pause(&db).await;
    let mut first = std::pin::pin!(acks.apply(&db, position));
    assert!(futures::poll!(&mut first).is_pending());
    acks.fence();
    let mut change = std::pin::pin!(db.run(false, move |tx| {
        tx.control(ControlState {
            control_version: 1,
            draining: true,
            retiring: false,
        })?;
        tx.position(9, None)
    }));
    assert!(futures::poll!(&mut change).is_pending());
    let delayed = CapacityPosition {
        acked_seq: 4,
        ..position
    };
    let current = CapacityPosition {
        ledger_epoch: 9,
        acked_seq: 2,
        ..position
    };
    let stale = CapacityPosition {
        stream_epoch: 0,
        acked_seq: 4,
        ..current
    };
    let mut rest = futures::future::join_all([delayed, current, stale].map(|p| acks.apply(&db, p)));
    assert!(futures::poll!(&mut rest).is_pending());
    gate.send(()).unwrap();
    assert!(first.await.unwrap());
    assert!(!change.await.unwrap());
    let accepted: Vec<_> = rest.await.into_iter().map(Result::unwrap).collect();
    assert_eq!(accepted, [false, true, false]);
    assert_eq!(advances(&observer), [1, 2]);
    assert!(db.stats().control.draining);
    assert_eq!(db.stats().ledger_epoch, 9);
}

#[tokio::test]
async fn cancelled_first_waiter_does_not_strand_followers_or_double_prune() {
    let dir = TempDir::new().unwrap();
    let (db, position, observer) = journal(&dir, 2).await;
    let acks = Pending::default();
    let gate = pause(&db).await;
    let mut first = Box::pin(acks.apply(&db, position));
    assert!(futures::poll!(&mut first).is_pending());
    let second = CapacityPosition {
        acked_seq: 2,
        ..position
    };
    let mut follower = std::pin::pin!(acks.apply(&db, second));
    assert!(futures::poll!(&mut follower).is_pending());
    drop(first);
    gate.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), follower)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(advances(&observer), [2]);
    assert_eq!(db.stats().acked_seq, 2);
    assert!(!acks.apply(&db, second).await.unwrap());
}

#[tokio::test]
async fn gap_rolls_back_cursor_and_deletion_for_all_waiters() {
    let dir = TempDir::new().unwrap();
    let (db, position, observer) = journal(&dir, 3).await;
    observer
        .execute("DELETE FROM capacity_event WHERE seq=2", [])
        .unwrap();
    let gate = pause(&db).await;
    let acks = Pending::default();
    let end = CapacityPosition {
        acked_seq: 3,
        ..position
    };
    let mut joined = futures::future::join_all([position, end].map(|p| acks.apply(&db, p)));
    assert!(futures::poll!(&mut joined).is_pending());
    gate.send(()).unwrap();
    assert!(joined.await.into_iter().all(|reply| reply.is_err()));
    assert!(advances(&observer).is_empty());
    assert_eq!(db.stats().acked_seq, 0);
    let count: u64 = observer
        .query_row("SELECT count(*) FROM capacity_event", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    drop(db);
    let reopened = Store::open(&cfg(&dir), false).await.unwrap();
    assert_eq!(reopened.stats().fault, Some("event_log_gap"));
    assert_eq!(reopened.stats().acked_seq, 0);
}
