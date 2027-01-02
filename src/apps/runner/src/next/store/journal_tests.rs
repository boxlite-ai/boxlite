use super::*;
use crate::next::tests::{cfg, create};

#[tokio::test]
async fn ledger_flush_is_once_per_transaction_and_rolls_back_with_events() {
    let dir = tempfile::TempDir::new().unwrap();
    let settings = cfg(&dir);
    let db = Store::open(&settings, true).await.unwrap();
    db.run(false, |tx| {
        tx.register("first", "test")?;
        tx.conn.execute_batch(
            "CREATE TEMP TABLE writes(end_seq INTEGER);
             CREATE TEMP TRIGGER monitor AFTER UPDATE OF event_seq ON host_meta
             BEGIN INSERT INTO writes VALUES(NEW.event_seq); END;
             CREATE TEMP TRIGGER inject BEFORE UPDATE OF event_seq ON host_meta
             BEGIN SELECT RAISE(ABORT,'injected flush failure'); END;",
        )
    })
    .await
    .unwrap();
    let append = |tx: &mut Tx<'_>| {
        let a = create("a");
        let b = create("b");
        tx.event(&a, a.reserved.unwrap(), true)?;
        tx.register("second", "test")?;
        tx.event(&b, b.reserved.unwrap(), true)?;
        tx.event(&a, a.reserved.unwrap(), false)
    };
    assert!(db.run(false, append).await.is_err());
    assert_eq!(db.stats().event_seq, 0);
    assert_eq!(db.stats().allocated, Resources::default());
    db.run(false, |tx| {
        assert!(!tx.conn.exists("SELECT 1 FROM capacity_event", [])?);
        assert!(tx.conn.exists(
            "SELECT 1 FROM host_meta WHERE event_seq=0 AND runner_process_id='first'",
            []
        )?);
        tx.conn.execute_batch("DROP TRIGGER inject")
    })
    .await
    .unwrap();
    assert_eq!(db.run(false, append).await.unwrap(), 3);
    db.run(false, |tx| {
        assert!(tx.conn.exists("SELECT count(*) FROM writes HAVING count(*)=1 AND max(end_seq)=3", [])?);
        assert!(tx.conn.exists("SELECT 1 FROM capacity_event WHERE seq=1 AND runner_process_id='first'", [])?);
        assert_eq!(tx.conn.query_row("SELECT count(*) FROM capacity_event WHERE seq IN (2,3) AND runner_process_id='second'", [], |row| row.get::<_,u32>(0))?,2);
        Ok(())
    }).await.unwrap();
    let bad = db
        .run(false, |tx| {
            let item = create("b");
            let amount = item.reserved.unwrap();
            tx.event(&item, amount, false)?;
            tx.event(&item, amount, false)?;
            tx.event(&item, amount, true)
        })
        .await;
    assert!(bad.is_err());
    let recovered = Store::open(&settings, false).await.unwrap();
    assert_eq!(recovered.stats().event_seq, 3);
    assert_eq!(recovered.stats().allocated, create("b").reserved.unwrap());
    assert_eq!(recovered.stats().event_bytes, db.stats().event_bytes);
}

#[tokio::test]
async fn stalled_writer_is_measured_before_sql_execution() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = Store::open(&cfg(&dir), true).await.unwrap();
    let (entered, waiting) = oneshot::channel();
    let (resume, gate) = std::sync::mpsc::channel();
    let blocked = db
        .try_batch(KindOfJob::Other, move |_| {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            Ok(())
        })
        .unwrap();
    waiting.await.unwrap();
    db.start_timing();
    let start = Instant::now();
    let queued = db.try_batch(KindOfJob::Lookup(2), |_| Ok(())).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    resume.send(()).unwrap();
    blocked.await.unwrap();
    let (_, timing) = queued.await.unwrap();
    timing.record(start, &[], &db);
    let report = db.timing_report();
    let lookup = &report["lookup"];
    assert!(lookup["queue_us"]["max"].as_u64().unwrap() >= 9000);
    assert_eq!(lookup["batch_jobs"]["max"], 1);
    assert_eq!(lookup["batch_items"]["max"], 2);
}
