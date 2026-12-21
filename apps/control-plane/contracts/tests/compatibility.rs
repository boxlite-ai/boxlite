#[path = "compatibility/v1.rs"]
mod v1;

#[test]
fn inventory_extension_preserves_old_frames_and_redacts_cursors() {
    use cp_contracts::rpc::*;
    use prost::Message;
    let raw = include_bytes!("fixtures/v2/inventory.bin");
    let tarpc::ClientMessage::Request(req) = decode_call(raw).unwrap() else {
        panic!()
    };
    assert_eq!(req.id, 7);
    assert_eq!(req.message.method(), Method::ListInventory);
    let inventory = req.message.inventory.unwrap();
    assert_eq!(inventory.cursor.as_deref(), Some("abc"));
    assert_eq!(inventory.limit, 2);
    assert!(!format!("{inventory:?}").contains("abc"));
    let reply = decode_reply(include_bytes!("fixtures/v2/page.bin")).unwrap();
    assert_eq!(reply.request_id, 7);
    let page = reply.message.unwrap().inventory.unwrap();
    assert_eq!(page.runner_id, "r7");
    assert_eq!((page.host_epoch, page.stream_epoch), (1, 1));
    assert!(page.entries.is_empty() && page.next_cursor.is_none());
    let old = Call::decode(include_bytes!("fixtures/v1/submit.bin").as_slice()).unwrap();
    assert!(old.inventory.is_none());
    let ack = Reply::decode(include_bytes!("fixtures/v1/ack.bin").as_slice()).unwrap();
    assert!(ack.inventory.is_none());
}

#[test]
fn independent_results_and_capacity_fixtures() {
    use cp_contracts::{rpc::RunnerResult, samples::*};
    use prost::Message;
    let reports = mixed_reports(500);
    assert_eq!(reports[3], reports[4]);
    assert_ne!(reports[2].operation_id, reports[3].operation_id);
    for report in reports {
        let result = RunnerResult::decode(report.result_bytes.as_slice()).unwrap();
        assert_eq!(result.kind, report.status);
        assert_eq!(result.operation_id, report.operation_id);
        assert_eq!(result.instance_id.is_some(), report.status == "STARTED");
    }
    let batches = capacity_replay();
    assert_eq!(batches[0].events[0], batches[1].events[1]);
    assert_eq!(batches[1], batches[2]);
}
