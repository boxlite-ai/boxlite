use cp_contracts::{redis::HashRecord, rpc::RegisterRunner, runner::*, samples::*};
use prost::Message;

// Only fields inspected by a pre-v3 reader. The original fixture covers all 12.
#[derive(PartialEq, Message)]
struct Old {
    #[prost(string, tag = "2")]
    process_id: String,
    #[prost(uint64, tag = "12")]
    acked_seq: u64,
}

#[test]
fn executable_is_append_only_and_legacy_hash_is_unverified() {
    let old = include_bytes!("fixtures/v3/register_legacy.bin");
    let new = include_bytes!("fixtures/v3/register.bin");
    let mut registration = RegisterRunner::decode(old.as_slice()).unwrap();
    assert!(registration.binary_digest.is_empty());
    assert_eq!(
        Old::decode(new.as_slice()).unwrap(),
        Old::decode(old.as_slice()).unwrap()
    );
    let (info, _, _) = host(10, State::Ready);
    registration.binary_digest = info.binary_digest.clone();
    assert_eq!(registration.encode_to_vec(), new);
    let mut map = info.fields().unwrap();
    assert_eq!(RunnerInfo::read(&map).unwrap(), info);
    map.remove("binary_digest");
    assert!(
        !RunnerInfo::read(&map)
            .unwrap()
            .matches_binary(&registration.binary_digest)
    );
    for bad in [
        "",
        "sha256:deadbeef",
        &info.binary_digest.to_uppercase(),
        &info.binary_digest[1..],
        &format!("{}0", info.binary_digest),
    ] {
        assert!(!valid_binary_digest(bad));
    }
}

#[test]
fn late_registration_cannot_replace_the_current_executable() {
    let (info, _, _) = host(10, State::Ready);
    let mut next = info.clone();
    next.binary_digest = format!("sha256:{}", "0".repeat(64));
    assert!(next.check_successor(&info).is_err());
    next.process_id = "restart".into();
    assert!(next.check_successor(&info).is_err());
    next.host_epoch += 1;
    next.check_successor(&info).unwrap();
    assert!(info.check_successor(&next).is_err());
    assert!(next.check_identity("other", &info.region_id).is_err());
    next.vm_instance_id = "01".into();
    assert!(
        next.check_identity(&info.project_id, &info.region_id)
            .is_err()
    );
}

#[test]
fn version_and_scope_must_move_together() {
    let base = pool();
    let mut c = base.clone();
    c.min_instances = 3;
    assert!(c.accept_after(&base).is_err());
    c.config_version += 1;
    c.accept_after(&base).unwrap();
    assert!(base.accept_after(&c).is_err());
    for zones in [vec![], vec!["us-east1-a"], vec!["us-east5-a", "us-east5-a"]] {
        let mut invalid = c.clone();
        invalid.regions[0].zones = zones.into_iter().map(String::from).collect();
        assert!(invalid.validate().is_err());
    }
    c.regions[0].machine_types.clear();
    assert!(c.validate().is_err());
    c = base.clone();
    c.min_instances = 11;
    assert!(c.validate().is_err());
}
