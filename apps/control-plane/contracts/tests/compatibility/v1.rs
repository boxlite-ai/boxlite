use cp_contracts::{
    events::BusinessEvent,
    redis::{HashRecord, Key, slot},
    rpc::*,
    samples::*,
    scheduling::{operation_id, queue_deadline},
    types::MAX_LUA,
};
use prost::Message;
use std::io::ErrorKind;
use tarpc::{ClientMessage, Response, ServerError};
macro_rules! fixture {
    ($p:literal) => {
        include_bytes!(concat!("../fixtures/v1/", $p)).as_slice()
    };
}
#[test]
fn wire_numbers() {
    assert_eq!(Method::try_from(0), Ok(Method::Unspecified));
    assert_eq!(Method::try_from(1), Ok(Method::Submit));
    assert_eq!(Method::try_from(2), Ok(Method::Events));
    assert_eq!(Method::try_from(3), Ok(Method::GetResults));
    assert_eq!(Method::try_from(4), Ok(Method::ReportCapacity));
    assert_eq!(Method::try_from(5), Ok(Method::Control));
    assert_eq!(Method::try_from(6), Ok(Method::Exec));
    assert_eq!(Method::try_from(7), Ok(Method::Stop));
    assert_eq!(Method::try_from(8), Ok(Method::Register));
    assert_eq!(Method::try_from(9), Ok(Method::ListInventory));
    assert_eq!(CapacityKind::try_from(0), Ok(CapacityKind::Unspecified));
    assert_eq!(CapacityKind::try_from(1), Ok(CapacityKind::Accept));
    assert_eq!(CapacityKind::try_from(2), Ok(CapacityKind::Release));
    let manifest: serde_json::Value = serde_json::from_slice(fixture!("numbers.json")).unwrap();
    assert_eq!(manifest["messages"]["RegisterReply"]["3"], "-");
    assert_eq!(
        RegisterReply {
            host_epoch: 1,
            ..Default::default()
        }
        .encode_to_vec(),
        [32, 1]
    );
    assert_eq!(unit().encode_to_vec(), [8, 232, 7, 16, 128, 4, 24, 128, 8]);
}
#[test]
fn decode_first_writer() {
    let expected: serde_json::Value = serde_json::from_slice(fixture!("expected.json")).unwrap();
    let ClientMessage::Request(req) = decode_call(fixture!("submit.bin")).unwrap() else {
        panic!()
    };
    assert_eq!(req.id, expected["request_id"]);
    assert_eq!(req.message.method(), Method::Submit);
    let item = &req.message.items[0];
    assert!(!item.supported_by(&[]));
    assert!(item.supported_by(&["isolation".into()]));
    assert_eq!(item.reservation.as_ref().unwrap().requested, Some(unit()));
    assert_eq!(
        item.reservation.as_ref().unwrap().attempt_no,
        expected["attempt_no"]
    );
    assert!(item.route.is_none());
    assert_eq!(item.traceparent, "");
    for (i, wire) in [
        fixture!("ack.bin"),
        fixture!("started.bin"),
        fixture!("failed.bin"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut reply = decode_reply(wire).unwrap();
        let e = &reply.message.as_ref().unwrap().events[0];
        let r = RunnerResult::decode(&*e.result_bytes).unwrap();
        assert_eq!(r.operation_id, expected["operation_id"]);
        assert_eq!(r.kind, expected["results"][i]);
        assert_eq!(r.kind, e.status);
        let original = e.result_bytes.clone();
        assert_ne!(
            r.encode_to_vec(),
            original,
            "unknown business fields must survive replay"
        );
        reply.request_id = 99;
        let replay = decode_reply(&encode_reply(reply).unwrap()).unwrap();
        assert_eq!(replay.request_id, 99);
        assert_eq!(replay.message.unwrap().events[0].result_bytes, original);
    }
}
#[test]
fn cancel_deadline_trace_and_errors() {
    let mut context = tarpc::context::current();
    context.trace_context.trace_id = 123u128.into();
    let req = tarpc::Request {
        context,
        id: 12,
        message: Call {
            method: Method::Events as i32,
            ..Default::default()
        },
    };
    let bytes = encode_call(ClientMessage::Request(req)).unwrap();
    let ClientMessage::Request(decoded) = decode_call(&bytes).unwrap() else {
        panic!()
    };
    assert_eq!(decoded.context.trace_context, context.trace_context);
    assert!(
        decoded
            .context
            .deadline
            .max(context.deadline)
            .duration_since(decoded.context.deadline.min(context.deadline))
            < std::time::Duration::from_millis(100)
    );
    let bytes = encode_call(ClientMessage::Cancel {
        trace_context: context.trace_context,
        request_id: 12,
    })
    .unwrap();
    assert!(matches!(
        decode_call(&bytes),
        Ok(ClientMessage::Cancel { request_id: 12, .. })
    ));
    let err = ServerError::new(ErrorKind::WouldBlock, "sensitive".into());
    let bytes = encode_reply(Response {
        request_id: 9,
        message: Err(err),
    })
    .unwrap();
    let err = decode_reply(&bytes).unwrap().message.unwrap_err();
    assert_eq!(err.kind, ErrorKind::WouldBlock);
    assert!(!err.detail.contains("sensitive"));
    for raw in [&[][..], &[8, 127], &[8], &[8, 1, 80, 1]] {
        assert!(decode_call(raw).is_err())
    }
}
#[test]
fn event_version_and_identity() {
    let e = BusinessEvent::decode(fixture!("audit.json")).unwrap();
    assert_eq!(e.event_id, "event-1");
    let mut newer = e.clone();
    newer.version += 1;
    assert!(BusinessEvent::decode(&serde_json::to_vec(&newer).unwrap()).is_err());
    let key = Some("01234567-1234-4333-8999-111111111111");
    assert_eq!(
        operation_id("org", "user", key).unwrap(),
        include_str!("../fixtures/v1/operation.txt").trim()
    );
    assert_ne!(
        operation_id("or", "guser", key),
        operation_id("org", "user", key)
    );
    assert_ne!(
        operation_id("org", "user", None),
        operation_id("org", "user", None)
    );
    assert!(operation_id("org", "user", Some("bad")).is_err());
}
#[test]
fn host_and_operation_slots_are_independent() {
    use Key::*;
    let s = |k: Key| slot(&k.name("local").unwrap());
    for k in [
        Snapshot("r7"),
        Ledger("r7"),
        Uncovered("r7"),
        Hold("r7", "op", 1),
        AutoStop("r7"),
    ] {
        assert_eq!(s(Registration("r7")), s(k))
    }
    assert_ne!(s(Registration("r7")), s(Registration("r8")));
    assert_eq!(s(Quota("07", "o")), s(Operation("07", "x")));
    assert_eq!(s(Queue("07", "p")), s(QueueLimit("07", "o")));
    assert_eq!(slot("123456789"), 0x31c3);
    assert!(Registration("{x}").name("local").is_err());
    assert_ne!(Regions.name("local"), Regions.name("test"));
    assert_eq!(Operation("07", "x").ttl_ms(false), None);
    assert_eq!(Operation("07", "x").ttl_ms(true), Some(86400000));
    assert_eq!(queue_deadline(1, 123000, 1), Some(120001));
    assert_eq!(queue_deadline(1, 5, 5), None);
}
#[test]
fn no_invented_samples_and_exact_integer_limits() {
    let (i, mut s, l) = host(5, State::Draining);
    assert!(i.drained_sample(&s, &l, 5));
    assert!(!i.drain_confirmed(&s, 15005));
    s.host_epoch += 1;
    assert!(!i.drain_confirmed(&s, 5));
    s.host_epoch -= 1;
    s.applied_control_rev = Some(0);
    assert!(!i.drain_confirmed(&s, 5));
    let mut fields = s.fields().unwrap();
    fields.remove("usage_mem_mib");
    assert!(cp_contracts::runner::RunnerSnapshot::read(&fields).is_err());
    s.usage.memory_mib = MAX_LUA + 1;
    assert!(s.fields().is_err());
    s.usage.memory_mib = u64::MAX;
    assert!(s.usage.pg_columns().is_none());
    assert!(s.usage.checked_add(unit()).is_none());
    assert!(Resources::default().checked_sub(unit()).is_none());
    let op = queued(1, 1);
    let f = op.fields().unwrap();
    assert!(!f.contains_key("ordered_tags"));
    assert_eq!(f["req_mem_mib"], "512");
    assert_eq!(
        cp_contracts::scheduling::CreateOperation::read(&f).unwrap(),
        op
    );
    let mut p = pool();
    assert_eq!(
        cp_contracts::config::PoolConfig::read(&p.fields().unwrap()).unwrap(),
        p
    );
    p.regions.push(p.regions[0].clone());
    assert!(p.validate().is_err());
}

#[test]
fn usage_and_billing_reference_the_same_run() {
    use cp_contracts::events::Fact;
    let usage = BusinessEvent::decode(fixture!("usage.json")).unwrap();
    let mut billing = BusinessEvent::decode(fixture!("billing.json")).unwrap();
    let Fact::Usage {
        instance_id,
        run_epoch,
        resources,
        duration_ms,
    } = usage.fact
    else {
        panic!()
    };
    assert_eq!((resources, duration_ms), (unit(), 10));
    let Fact::Billing {
        instance_id: id,
        run_epoch: epoch,
        usage_event_id,
    } = &mut billing.fact
    else {
        panic!()
    };
    assert_eq!(
        (&*id, *epoch, &*usage_event_id),
        (&instance_id, run_epoch, &usage.event_id)
    );
    usage_event_id.clear();
    assert!(BusinessEvent::decode(&serde_json::to_vec(&billing).unwrap()).is_err());
}
