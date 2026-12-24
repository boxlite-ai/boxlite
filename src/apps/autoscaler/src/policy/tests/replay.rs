//! Offline policy replay. The inventory supplies identity and physical shape.
//! Utilization, queue, admission and time are synthetic, never deletion authority.
use super::*;
use cp_contracts::samples::State;

fn sample(id: &str, now: u64, physical: Resources) -> Sample {
    let (mut info, mut snapshot, mut ledger) = host(now, State::Ready);
    info.vm_instance_id = id.to_owned();
    info.runner_id = id.to_owned();
    snapshot.runner_id = id.to_owned();
    ledger.runner_id = id.to_owned();
    info.physical = physical;
    snapshot.physical = physical;
    (info, snapshot, ledger)
}

#[tokio::test]
async fn ultra_replay() {
    let ids: Vec<_> = match std::env::var_os("CP_ULTRA_REPLAY_INVENTORY") {
        None => {
            for count in 1..=4 {
                let ids = (1..=count).map(|i| i.to_string()).collect::<Vec<_>>();
                run(&ids).await;
            }
            return;
        }
        Some(file) => {
            let vms: Vec<crate::gcp::Vm> =
                serde_json::from_reader(std::fs::File::open(file).unwrap()).unwrap();
            vms.into_iter()
                .map(|vm| {
                    assert!(vm.labeled());
                    assert_eq!(vm.machine, "n4-standard-32");
                    assert_eq!(vm.status, "RUNNING");
                    assert_eq!(vm.labels["boxlite-stage"], "ultra");
                    assert_eq!(vm.labels["boxlite-channel"], "mock");
                    vm.id
                })
                .collect()
        }
    };
    run(&ids).await;
}

async fn run(ids: &[String]) {
    assert!((1..=4).contains(&ids.len()));
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        ids.len()
    );
    let mut b = budget();
    let shape = Resources {
        cpu_milli: 32000,
        memory_mib: 131072,
        disk_bytes: 640 << 30,
    };
    b.candidates[0].physical = shape;
    b.candidates[0].machine = "n4-standard-32".into();

    let fleet = |now| {
        ids.iter()
            .map(|id| sample(id, now, shape))
            .collect::<Vec<_>>()
    };
    let mut rows = queue();
    for row in &mut rows {
        row.operation.requested.cpu_milli = 16000;
    }
    let grants = [quota()];
    for pressure in [70, 80, 0] {
        let mut samples = fleet(0);
        for (_, snapshot, _) in &mut samples {
            snapshot.usage.cpu_milli = shape.cpu_milli * pressure / 100;
        }
        let mut i = input(0, &samples, &b);
        i.limits.single_step = true;
        i.limits.min = 1;
        i.limits.max = 4;
        if pressure == 0 {
            i.waiting = &rows;
            i.grants = &grants;
        }
        let d = Engine::default().decide(i).await.unwrap();
        println!(
            "ids={ids:?} cpu={pressure} eligible={} add={:?}",
            d.eligible, d.add
        );
        assert_eq!(d.ready as usize, ids.len());
        assert_eq!(d.eligible, if pressure == 0 { 5 } else { 0 });
        assert_eq!(d.add, [u32::from(pressure != 70 && ids.len() < 4)]);
    }

    let mut engine = Engine::configured(0.3, ScaleIn::ULTRA_TEST).unwrap();
    for tick in 0..=58 {
        let now = tick * 5000;
        let mut samples = fleet(now);
        if tick == 21 {
            samples[0].1.heartbeat_valid_until_ms = now;
        }
        let mut i = input(now, &samples, &b);
        i.limits.single_step = true;
        i.limits.min = 1;
        i.limits.max = 4;
        let result = engine.decide(i).await;
        if tick == 21 {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("untrusted fleet"));
            continue;
        }
        let d = result.unwrap();
        if tick < 58 || ids.len() == 1 {
            assert!(d.drain.is_empty(), "early drain at tick {tick}");
        } else {
            println!("proposed only: {:?}", d.drain);
            assert_eq!(d.drain.len(), 1);
            assert!(ids.contains(&d.drain[0]));
        }
    }
}
