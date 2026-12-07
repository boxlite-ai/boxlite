use super::*;

#[tokio::test]
async fn inventory_rpc_preserves_status_and_defaults_legacy_guest() {
    let mut fixture = RpcFixture::new().await;
    for (wire, expected) in [
        ("", "running"),
        ("running", "running"),
        ("completed", "completed"),
    ] {
        *fixture.inventory.lock().unwrap() = vec![boxlite_shared::ExecutionInfo {
            execution_id: "retained-id".into(),
            argv: vec!["pytest".into(), "-q".into()],
            started_at: 123,
            tty: true,
            status: wire.into(),
            ..Default::default()
        }];
        let inventory = within_deadline(fixture.interface.list_executions())
            .await
            .unwrap();
        assert_eq!(inventory[0].execution_id, "retained-id");
        assert_eq!(inventory[0].argv, ["pytest", "-q"]);
        assert_eq!(inventory[0].started_at, 123);
        assert!(inventory[0].tty);
        assert_eq!(inventory[0].status, expected);
    }
    fixture.inventory.lock().unwrap()[0].status = "invalid".into();
    assert!(matches!(
        within_deadline(fixture.interface.list_executions()).await,
        Err(BoxliteError::Internal(_))
    ));
}

#[tokio::test]
async fn inventory_rpc_accepts_aggregate_metadata_above_four_mib() {
    let mut fixture = RpcFixture::new().await;
    *fixture.inventory.lock().unwrap() = (0..60)
        .map(|index| boxlite_shared::ExecutionInfo {
            execution_id: format!("retained-{index}"),
            argv: vec!["x".repeat(80 * 1024)],
            status: "completed".into(),
            ..Default::default()
        })
        .collect();

    let inventory = within_deadline(fixture.interface.list_executions())
        .await
        .expect("the retained inventory must fit in one list response");
    assert_eq!(inventory.len(), 60);
    for (index, info) in inventory.iter().enumerate() {
        assert_eq!(info.execution_id, format!("retained-{index}"));
        assert_eq!(info.status, "completed");
        assert_eq!(info.argv, ["x".repeat(80 * 1024)]);
    }
}
