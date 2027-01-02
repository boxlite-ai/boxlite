use cp_contracts::{
    dispatch::{CapacityPosition, RegisterRunnerRequest, RegisterRunnerResponse},
    redis::{HashRecord, native::RunnerInfo},
    samples::{State, native_host},
    types::Resources,
};
use prost::Message;
use std::collections::BTreeMap;

#[test]
fn result_batch_has_a_new_wire_method_and_old_readers_skip_it() {
    use cp_contracts::dispatch::{
        ConfirmOutcome, ConfirmResultRequest, ConfirmResultsRequest, ConfirmResultsResponse,
        RunnerRequest, RunnerResponse, runner_request::Msg as Request,
        runner_response::Msg as Reply,
    };

    #[derive(Message)]
    struct LegacyRequest {
        #[prost(message, optional, tag = "3")]
        confirm: Option<ConfirmResultRequest>,
    }

    let single = [26, 13, 10, 1, b'o', 18, 1, b'i', 24, 1, 32, 2, 42, 1, b'p'];
    let item = LegacyRequest::decode(single.as_slice())
        .unwrap()
        .confirm
        .unwrap();
    let old = RunnerRequest {
        msg: Some(Request::ConfirmResult(item.clone())),
    };
    assert_eq!(old.encode_to_vec(), single);

    let batch = RunnerRequest {
        msg: Some(Request::ConfirmResults(ConfirmResultsRequest {
            items: vec![item],
        })),
    };
    let bytes = batch.encode_to_vec();
    assert_eq!(bytes, [vec![74, 15, 10], single[1..].to_vec()].concat());
    assert!(
        LegacyRequest::decode(bytes.as_slice())
            .unwrap()
            .confirm
            .is_none()
    );
    let response = RunnerResponse {
        msg: Some(Reply::ConfirmResults(ConfirmResultsResponse {
            runner_process_id: "p".into(),
            outcomes: vec![
                ConfirmOutcome::Confirmed as i32,
                ConfirmOutcome::NotFound as i32,
            ],
        })),
    };
    assert_eq!(response.encode_to_vec(), [74, 7, 10, 1, b'p', 18, 2, 1, 2]);
}

#[test]
fn native_wire_numbers_are_independent_of_prototype_registration() {
    let r = RegisterRunnerRequest::decode(
        &[
            104, 1, 114, 1, b'i', 122, 1, b'b', 128, 1, 42, 138, 1, 1, b'p',
        ][..],
    )
    .unwrap();
    assert!(r.recovered);
    assert_eq!(r.image_digest, "i");
    assert_eq!(r.binary_digest, "b");
    assert_eq!(r.boot_seq, 42);
    assert_eq!(r.supported_wire_formats, ["p"]);
    assert_eq!(
        CapacityPosition::decode(&[8, 1, 16, 2, 24, 3][..])
            .unwrap()
            .ledger_epoch,
        3
    );
}

#[test]
fn registration_reply_accepts_absent_and_repeated_image_refs() {
    // Runner and process IDs (tags 1 and 8), followed by two entries at tag 9.
    let wire = b"\x0a\x01h\x42\x01p\x4a\x04base\x4a\x04node";
    let old = RegisterRunnerResponse::decode(&wire[..6]).unwrap();
    assert!(old.curated_image_refs.is_empty());
    let reply = RegisterRunnerResponse::decode(&wire[..]).unwrap();
    assert_eq!(reply.runner_id, "h");
    assert_eq!(reply.runner_process_id, "p");
    assert_eq!(reply.curated_image_refs, ["base", "node"]);
    assert_eq!(reply.encode_to_vec(), wire);
}

#[test]
fn process_spelling_cannot_establish_a_restart() {
    let (mut old, _, _) = native_host(1, State::Ready);
    old.runner_process_id = "abcdefab-0000-4000-8000-000000000008".into();
    let mut next = old.clone();
    next.boot_seq += 1;
    for spelling in [
        old.runner_process_id.replace('-', ""),
        old.runner_process_id.to_uppercase(),
    ] {
        next.runner_process_id = spelling;
        assert!(next.check_successor(&old).is_err());
    }
}

#[test]
fn registration_retries_do_not_replace_a_new_boot() {
    let (old, _, _) = native_host(1, State::Ready);
    let mut current = RunnerInfo::read(&old.fields().unwrap()).unwrap();
    current.check_successor(&old).unwrap();
    current.rpc_addr.push('1');
    assert!(current.check_successor(&old).is_err());
    current.runner_process_id = uuid::Uuid::new_v4().to_string();
    assert!(current.check_successor(&old).is_err());
    current.boot_seq += 1;
    current.check_successor(&old).unwrap();
    let mut replacement = current.clone();
    replacement.vm_instance_id = "123456789".into();
    assert_ne!(replacement.vm_instance_id, old.vm_instance_id);
    assert!(replacement.check_successor(&old).is_err());
    assert!(old.check_successor(&current).is_err());
    current.supported_wire_formats.clear();
    assert!(current.check_successor(&old).is_err());
}

#[test]
fn adoption_advances_only_to_a_fresh_reconciled_sample() {
    let (mut r, mut s, mut l) = native_host(1, State::Ready);
    let startup = Resources {
        cpu_milli: 1600,
        memory_mib: 1024,
        disk_bytes: 0,
    };
    let mut index = BTreeMap::from([(2, startup), (4, startup)]);
    l.held_estimate = startup
        .checked_add(startup)
        .unwrap()
        .checked_add(startup)
        .unwrap();
    s.snapshot_seq = 2;
    s.heartbeat_seq = 2;
    s.event_seq = 4;
    s.sampled_through = 2;
    s.physical.disk_bytes *= 2;
    s.heartbeat_valid_until_ms = 60001;
    s.snapshot_valid_until_ms = 60001;
    assert!(!r.adopt(&s, &mut l, 100, &mut index));
    assert_ne!(r.physical, s.physical);
    l.applied_through = 4;
    assert!(r.adopt(&s, &mut l, 100, &mut index));
    assert_eq!(r.physical, s.physical);
    assert_eq!(r.route_until_ms, 60001);
    assert_eq!(index, BTreeMap::from([(4, startup)]));
    assert_eq!(l.held_estimate.cpu_milli, 3200);
    assert!(r.can_create(&s, &l, 101));
    let saved = (r.clone(), l.clone(), index.clone());
    for cause in 0..6 {
        let mut stale = s.clone();
        stale.snapshot_seq = 3;
        stale.heartbeat_seq = 3;
        match cause {
            0 => stale = s.clone(),
            1 => stale.sampled_through = 1,
            2 => stale.runner_process_id = uuid::Uuid::new_v4().to_string(),
            3 => stale.ledger_epoch += 1,
            4 => stale.snapshot_valid_until_ms += 1,
            _ => stale.applied_control_rev = None,
        }
        assert!(!r.adopt(&stale, &mut l, 101, &mut index));
        assert_eq!((r.clone(), l.clone(), index.clone()), saved);
    }
    s.heartbeat_seq = 3;
    s.snapshot_seq = 3;
    s.sampled_through = 4;
    assert!(!r.can_create(&s, &l, 101));
    assert!(r.adopt(&s, &mut l, 102, &mut index));
    assert_eq!(l.held_estimate, startup);
    assert!(index.is_empty());
    assert!(r.sample_matches(&s, &l, 60001));
    assert!(!r.sample_matches(&s, &l, 60002));
    r.route_until_ms = 103;
    s.heartbeat_seq = 4;
    s.snapshot_seq = 4;
    assert!(!r.adopt(&s, &mut l, 103, &mut index));
}
