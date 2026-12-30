//! Exercise the existing plan writer across two terms. The Lease and Compute
//! services are loopback fixtures. No writer is given a real cloud endpoint.
use super::*;
use cp_autoscaler::{
    gcp::{Cloud, Config},
    leader_election::{Election, Grant},
    plan_store::{NewPlan, Store},
};
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Receipt {
    Saved,
    Unsaved,
    Disconnected,
}

async fn term(env: &str) -> Test<(Election, Grant)> {
    let lease = json!({
        "apiVersion":"coordination.k8s.io/v1","kind":"Lease",
        "metadata":{"namespace":format!("cp-{env}"),"name":"autoscaler-next","resourceVersion":"1"},
        "spec":{}
    });
    let server = recorder::Server::start(move |req| {
        let mut reply = lease.clone();
        if req.method() == reqwest::Method::PUT {
            reply = serde_json::from_slice(req.body()).unwrap();
            reply["metadata"]["resourceVersion"] = json!("2");
        }
        recorder::reply(200, reply.to_string())
    })
    .await;
    let election = Election::local_proxy(env, Uuid::new_v4(), &server.url)?;
    let grant = election.tick().await?.ok_or("no synthetic lease")?;
    Ok((election, grant))
}

struct Compute {
    _server: recorder::Server,
    cloud: Cloud,
    calls: Arc<AtomicUsize>,
    operation_id: String,
    namesake: Arc<AtomicBool>,
}

async fn compute(rig: &Rig, target: &Target, pool: &str, receipt: Receipt) -> Test<Compute> {
    let cfg = &rig.cfg;
    let env = &cfg.environment;
    let zone = &target.zone;
    let project = &target.project_id;
    let config: Config = serde_json::from_value(json!({
        "environment":env,"project":project,"region":cfg.region,"pool_id":pool,"config_version":1,
        "network":"test","subnet":"test","bucket":"test","template":"test","template_version":"v1",
        "endpoints":{"api":format!("https://api.{env}.internal:8443"),
          "envoy":format!("redis://envoy.{env}.internal:6379"),"otlp":format!("http://otel.{env}.internal:4318")},
        "storage":{"boot_gib":100,"data_gib":640,"iops":3600,"throughput_mibps":290},
        "machines":[{"machine":"m1","zone":zone,"cost":1,"capabilities":["kvm"]}],
        "hourly_budget_micros":1
    }))?;
    let prefix = format!("projects/{project}/zones/{zone}");
    let vm = json!({
        "name":target.name,"id":target.vm_instance_id,"status":"RUNNING","zone":format!("zones/{zone}"),
        "selfLink":format!("{prefix}/instances/{}",target.name),"machineType":"m1","labelFingerprint":"x",
        "labels":{"boxlite-plan":"p1","boxlite-pool":"next","boxlite-stage":env,
                  "boxlite-role":"runner","boxlite-host":target.vm_instance_id},
        "disks":[{"deviceName":"boot","source":format!("{prefix}/disks/boot"),"autoDelete":true},
                 {"deviceName":"data","source":format!("{prefix}/disks/data"),"autoDelete":false}]
    });
    let operation_id = format!("operation-{}", Uuid::new_v4());
    let operation = json!({
        "name":operation_id,"targetId":target.vm_instance_id,
        "clientOperationId":target.delete_request_id,"operationType":"delete",
        "kind":"compute#operation","status":"DONE","targetLink":vm["selfLink"],"zone":prefix
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let writes = calls.clone();
    let scope = format!("zones/{zone}");
    let path = format!("/compute/v1/{prefix}/instances/{}", target.name);
    let query = format!("requestId={}", target.delete_request_id);
    let namesake = Arc::new(AtomicBool::new(false));
    let replaced = namesake.clone();
    let operations = format!("/compute/v1/{prefix}/operations");
    let instances = format!("/compute/v1/{prefix}/instances");
    let filter = format!("clientOperationId = \"{}\"", target.delete_request_id);
    let compute = recorder::Server::try_respond(move |req| {
        let deleted=writes.load(Ordering::Acquire)>0;
        let value = match *req.method() {
            reqwest::Method::GET if req.uri().path().ends_with("/aggregated/instances") && !deleted =>
                json!({"items":{&scope:{"instances":[vm]}}}),
            reqwest::Method::GET if req.uri().path()==path && !deleted =>vm.clone(),
            reqwest::Method::DELETE => {
                if writes.fetch_add(1, Ordering::AcqRel)!=0 || req.uri().path()!=path || req.uri().query()!=Some(query.as_str()) {
                    return Ok(recorder::reply(409, ""));
                }
                if receipt==Receipt::Disconnected{
                    return Err(std::io::Error::other("drop the first deletion reply"));
                }
                operation.clone()
            }
            reqwest::Method::GET if req.uri().path()==operations && deleted => {
                let mut params=url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes());
                if !matches!(params.next(),Some((k,v)) if k=="filter" && v==filter) || params.next().is_some(){
                    return Ok(recorder::reply(400,""));
                }
                json!({"kind":"compute#operations","items":[operation]})
            }
            reqwest::Method::GET if req.uri().path()==instances && req.uri().query().is_none() && deleted => {
                if replaced.load(Ordering::Acquire){
                    json!({"kind":"compute#instanceList","items":[{"id":"9007199254740992","name":vm["name"]}]})
                } else {
                    json!({"kind":"compute#instanceList"})
                }
            }
            _=>return Ok(recorder::reply(405,"")),
        };
        Ok(recorder::reply(200,value.to_string()))
    }).await;
    let cloud = Cloud::local(config, &compute.url)?;
    Ok(Compute {
        _server: compute,
        cloud,
        calls,
        operation_id,
        namesake,
    })
}

async fn check_handoff(interruption: Receipt) -> Test {
    use cp_api::Deletion;
    let rig = runner().await?;
    let sample = native::observe(&rig, |(i, s, l)| i.can_create(s, l, now())).await?;
    let cfg = &rig.cfg;
    let env = &cfg.environment;
    let project = &sample.0.project_id;
    let store = Store::new(rig.db.clone(), env, &cfg.region, project)?;
    let pool = format!("{env}-{}-next", cfg.region);
    sqlx::query("INSERT INTO pool_control(env,region_id,pool_id,stable_candidate_tag,stable_manifest_sha256)
                 VALUES($1,$2,$3,'v1',repeat('a',64))")
        .bind(env).bind(&cfg.region).bind(&pool).execute(rig.db.pool()).await?;
    let original = original_vm(&rig, &sample, false)?;
    let target = original.transition(Stage::Deleting, original.control_rev + 2);
    let fixture = compute(&rig, &target, &pool, interruption).await?;
    let vms = fixture.cloud.inventory().await?;
    let [vm] = vms.as_slice() else {
        return Err("expected one fixture VM".into());
    };
    let (first, writer) = term(env).await?;
    let base = store.takeover(&writer).await?;
    let spec = NewPlan {
        plan_id: original.plan_id.clone(),
        request_id: Uuid::new_v4().to_string(),
        action: "drain".into(),
        target_count: 1,
        config_version: 1,
        request_spec: original.request_spec(Origin::Automatic)?,
        expires_at_ms: None,
    };
    let planned = store.create(&writer, &base, &spec).await?;
    let draining = store
        .advance(&writer, &planned, "draining", json!({"target":original}))
        .await?;
    // The fixture starts with a synthetic prior retirement. Only inspect the
    // recorded decision and observations after the handoff.
    let mut progress = json!({"target":target,"vm":vm});
    let mut pending = store
        .advance(&writer, &draining, "deleting", progress.clone())
        .await?;
    let result = fixture
        .cloud
        .delete_guarded(vm, &target.delete_request_id, || writer.check())
        .await;
    match interruption {
        Receipt::Disconnected => {
            use cp_common::error::{Error, Kind};
            let error = result.unwrap_err();
            assert_eq!(
                error.downcast_ref::<Error>().map(Error::kind),
                Some(Kind::UnknownWrite)
            );
        }
        Receipt::Saved | Receipt::Unsaved => {
            let receipt = result?;
            assert_eq!(receipt.operation_id, fixture.operation_id);
            if interruption == Receipt::Saved {
                progress["operation_id"] = json!(receipt.operation_id);
                pending = store
                    .advance(&writer, &pending, "deleting", progress)
                    .await?;
            }
        }
    }
    drop(first);
    assert!(writer.check().is_err());
    let (_second, reader) = term(env).await?;
    let recovered = store.takeover(&reader).await?;
    let [plan] = recovered.plans.as_slice() else {
        return Err("expected the original plan".into());
    };
    assert_ne!(writer.id(), reader.id());
    assert_eq!(plan.revision, pending.revision + 1);
    assert_eq!(plan.spec, spec);
    assert_eq!(plan.status, "deleting");
    let current: Target = serde_json::from_value(plan.summary["target"].clone())?;
    assert_eq!(current, target);
    assert!(current.operation_id.is_none());
    assert_eq!(
        plan.summary.get("operation_id").and_then(Value::as_str),
        (interruption == Receipt::Saved).then_some(fixture.operation_id.as_str())
    );
    // The new term reads the committed target, then looks up the original
    // request on the loopback server. It has no access to the first response.
    let vm = serde_json::from_value(plan.summary["vm"].clone())?;
    let saved = plan.summary.get("operation_id").and_then(Value::as_str);
    let read = || {
        fixture
            .cloud
            .deleted(&vm, &current.delete_request_id, saved)
    };
    let operation_id = read().await?.ok_or("missing original operation")?;
    assert_eq!(operation_id, fixture.operation_id);
    let mut next = executor(&current, &sample);
    next.authority.writer_term = reader.id().into();
    next.authority.plan_revision = plan.revision;
    next.authority.pool_revision = recovered.control.revision;
    next.requests
        .push(("drain/removed".into(), serde_json::to_vec(&current)?));
    next.authority.deletion = Some(Deletion {
        target: current.clone(),
        operation_id,
        original_gone: true,
        protection_continuous: true,
    });
    next.removal = Some(observed_disks(false));
    let mut previous = next.clone();
    previous.authority.writer_term = writer.id().into();
    let (old, endpoint) = peer(&rig, previous).await?;
    response(
        endpoint
            .post("drain/removed")
            .bearer_auth(&next.token)
            .json(&current),
        409,
    )
    .await?;
    assert_eq!(next.removal_reads.load(Ordering::Relaxed), 0);
    drop(endpoint);
    old.shutdown().await;
    let (boxes, api) = peer(&rig, next.clone()).await?;
    let client = api.scaler(next.token)?;
    for _ in 0..2 {
        let evidence = client.confirm_removed(&current).await?;
        assert!(evidence.disks_reconciled && !evidence.credentials_revoked);
        assert!(
            current
                .settled(
                    true,
                    evidence.disks_reconciled,
                    evidence.credentials_revoked
                )
                .is_err()
        );
        assert_eq!(store.snapshot().await?, recovered);
    }
    assert_eq!(next.removal_reads.load(Ordering::Relaxed), 2);
    // A replacement with the same name blocks the observation before any
    // new call to the API. Read-only retries cannot delete the replacement.
    fixture.namesake.store(true, Ordering::Release);
    for _ in 0..2 {
        assert!(read().await?.is_none());
    }
    assert_eq!(next.removal_reads.load(Ordering::Relaxed), 2);
    assert_eq!(store.snapshot().await?, recovered);
    assert_eq!(fixture.calls.load(Ordering::Relaxed), 1);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn takeover_keeps_the_original_vm_with_or_without_a_saved_receipt() -> Test {
    check_handoff(Receipt::Saved).await?;
    check_handoff(Receipt::Unsaved).await?;
    check_handoff(Receipt::Disconnected).await
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Handoff {
    BeforeAcceptance,
    ReplyLost,
    CancelBeforeStopLands,
}

// Use the same primary and two real writer terms. The old endpoint pauses
// after verifying its grant, just before applying the control decision.
async fn rotate_at_drain(action: &'static str, timing: Handoff) -> Test {
    // Keep the last adopted snapshot stable while choosing the exact
    // handoff point. Only the real Runner can publish the next decision.
    let (rig, paused) = ledger::paused_runner(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 8 << 30,
        },
        format!("local-ops{}", Uuid::new_v4().simple()),
    )
    .await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await
    .map_err(|e| format!("initial heartbeat: {e}"))?;
    let env = &rig.cfg.environment;
    let store = Store::new(rig.db.clone(), env, &rig.cfg.region, &ready.0.project_id)?;
    let (first, old) = term(env).await?;
    let planned = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut writer = executor(&planned, &ready);
    writer.authority.writer_term = old.id().into();
    plan_from(&rig, &planned, &writer.authority, Origin::Automatic).await?;
    writer
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&planned)?));
    let (target, sample, intent) = if action == "drain/resume" {
        let (boxes, endpoint) = peer(&rig, writer.clone()).await?;
        let api = endpoint.scaler(writer.token.clone())?;
        let stopped = api
            .advance(&planned, &ready, now(), Intent::Proceed)
            .await?;
        paused.store(false, Ordering::Release);
        let drained = native::observe(&rig, |(i, s, l)| {
            i.drain_confirmed(s, now()) && i.sample_matches(s, l, now())
        })
        .await?;
        paused.store(true, Ordering::Release);
        persist_stage(&rig, &mut writer, &stopped, "draining").await?;
        let cancel = api
            .advance(&stopped, &drained, now(), Intent::Cancel)
            .await?;
        persist_stage(&rig, &mut writer, &cancel, "cancelling").await?;
        for name in ["drain/inspect", "drain/resume"] {
            writer
                .requests
                .push((name.into(), serde_json::to_vec(&cancel)?));
        }
        drop(endpoint);
        boxes.shutdown().await;
        (cancel, drained, Intent::Cancel)
    } else {
        (planned, ready, Intent::Proceed)
    };

    let accepted = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    if timing != Handoff::BeforeAcceptance {
        let (accepted, release) = (accepted.clone(), release.clone());
        writer.before_drain = Some(Arc::new(move || {
            accepted.notify_one();
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    tokio::time::timeout(Duration::from_secs(4), release.notified())
                        .await
                        .expect("writer takeover");
                });
            });
        }));
        writer.cut_reply = Some((action, Default::default()));
    }
    let (boxes, endpoint) = peer(&rig, writer.clone()).await?;
    let takeover = async {
        if timing != Handoff::BeforeAcceptance {
            tokio::time::timeout(Duration::from_secs(4), accepted.notified())
                .await
                .map_err(|_| "operation not accepted")?;
        }
        drop(first);
        assert!(old.check().is_err());
        let (election, grant) = term(env).await?;
        let state = store.takeover(&grant).await?;
        let at = std::time::Instant::now();
        assert_ne!(grant.id(), old.id());
        let [plan] = state.plans.as_slice() else {
            return Err("missing plan after takeover".into());
        };
        assert_eq!(plan.revision, writer.authority.plan_revision + 1);
        assert_eq!(plan.summary["target"], json!(target));
        if timing == Handoff::CancelBeforeStopLands {
            let cancel = target.transition(Stage::Cancelling, target.control_rev);
            store
                .advance_checked(&grant, plan, "cancelling", json!({"target":cancel}), &state)
                .await?;
        }
        release.notify_one();
        Test::Ok((election, grant, at))
    };
    let send = async {
        if timing != Handoff::BeforeAcceptance {
            endpoint
                .lose_reply(&writer, &target, &sample, intent)
                .await?;
        }
        Test::Ok(())
    };
    let ((_election, grant, at), ()) = tokio::try_join!(takeover, send)?;
    paused.store(false, Ordering::Release);
    // A fresh request by the old term must fail even after a lost response.
    response(
        endpoint
            .post(action)
            .bearer_auth(&writer.token)
            .json(&target),
        409,
    )
    .await?;
    let revision = target.control_rev + u64::from(timing != Handoff::BeforeAcceptance);
    let stopped = revision == 2;
    let local: (u64, bool) =
        rig.sqlite()?
            .query_row("SELECT control_version,draining FROM host_meta", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    assert_eq!(local, (revision, stopped));
    let row = rig.fields(Key::Registration(&target.runner_id)).await?;
    assert_eq!(row["control_rev"], revision.to_string());
    assert_eq!(row["draining"], if stopped { "1" } else { "0" });
    drop(endpoint);
    boxes.shutdown().await;
    if timing == Handoff::BeforeAcceptance {
        return rig.shutdown().await;
    }

    let latest = native::observe(&rig, |(i, s, l)| {
        i.control_rev == revision
            && i.sample_matches(s, l, now())
            && if stopped {
                i.drain_confirmed(s, now())
            } else {
                i.can_create(s, l, now()) && s.accepting_start
            }
    })
    .await
    .map_err(|e| format!("wait for Runner control {revision}: {e}"))?;
    paused.store(true, Ordering::Release);
    assert_eq!(latest.1.applied_control_rev, Some(revision));
    assert!(latest.1.heartbeat_seq > sample.1.heartbeat_seq);
    let state = store.snapshot().await?;
    let [plan] = state.plans.as_slice() else {
        return Err("lost the original plan".into());
    };
    let current: Target = serde_json::from_value(plan.summary["target"].clone())?;
    assert!(current.matches(&latest.0));
    assert_eq!(current.plan_id, target.plan_id);
    let mut reader = executor(&current, &latest);
    reader.authority.writer_term = grant.id().into();
    reader.authority.plan_revision = plan.revision;
    reader.authority.pool_revision = state.control.revision;
    reader
        .requests
        .push(("drain/inspect".into(), serde_json::to_vec(&current)?));
    if timing == Handoff::CancelBeforeStopLands {
        reader
            .requests
            .push(("drain/resume".into(), serde_json::to_vec(&current)?));
    }
    let (second, api) = peer(&rig, reader.clone()).await?;
    let next = api
        .scaler(reader.token)?
        .advance(&current, &latest, now(), intent)
        .await?;
    paused.store(false, Ordering::Release);
    let (status, stage, applied) = if current.stage == Stage::Cancelling {
        ("resuming", Stage::Resuming, 3)
    } else {
        ("draining", Stage::Draining, 2)
    };
    assert_eq!(next, target.transition(stage, applied));
    let saved = store
        .advance_checked(&grant, plan, status, json!({"target":next}), &state)
        .await?;
    assert_eq!(store.snapshot().await?.plans, vec![saved]);
    assert_eq!(rig.runner.progress().control.control_version, applied);
    let row = rig.fields(Key::Registration(&target.runner_id)).await?;
    assert_eq!(row["control_rev"], applied.to_string());
    assert_eq!(row["drain_plan_id"], current.plan_id);
    eprintln!("{action} {timing:?} persisted in {:?}", at.elapsed());
    drop(api);
    second.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn term_rotation_before_stop() -> Test {
    rotate_at_drain("drain/stop", Handoff::BeforeAcceptance).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn term_rotation_before_resume() -> Test {
    rotate_at_drain("drain/resume", Handoff::BeforeAcceptance).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn term_rotation_during_stop() -> Test {
    rotate_at_drain("drain/stop", Handoff::ReplyLost).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn term_rotation_during_resume() -> Test {
    rotate_at_drain("drain/resume", Handoff::ReplyLost).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn term_rotation_while_cancelling() -> Test {
    rotate_at_drain("drain/stop", Handoff::CancelBeforeStopLands).await
}
