use super::*;

fn text(id: &str, bytes: usize) -> AgentItem {
    AgentItem::message(
        id.into(),
        AgentItemKind::AgentMessage,
        AgentItemStatus::Completed,
        &"x".repeat(bytes),
    )
}

fn edit(changes: usize, patch: &str) -> AgentItem {
    AgentItem::tool_call(
        "call".into(),
        AgentItemStatus::Completed,
        AgentToolCall {
            name: "patch".into(),
            kind: AgentToolKind::Edit,
            title: Some("t".repeat(1 << 20)),
            input: None,
            output: None,
            changes: (0..changes)
                .map(|n| AgentFileChange {
                    kind: AgentFileChangeKind::Modify,
                    path: format!("src/{n}.rs"),
                    old_path: None,
                    patch: Some(patch.to_owned()),
                })
                .collect(),
        },
    )
}

/// Read every page of fixed records and return the item IDs, page by page.
fn read_all(records: &[(&str, Vec<AgentItem>)], page_size: u32) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut page_token = None;
    loop {
        let mut page = PageBuilder::new(&AgentPageOptions {
            page_size: Some(page_size),
            page_token,
        })
        .unwrap();
        let mut consumed = 0;
        for (record, parts) in records {
            page.offer(None, record, parts.clone());
            consumed += 1;
            if page.is_full() {
                break;
            }
        }
        let page = page.finish(consumed < records.len()).unwrap();
        assert!(json_size(&page.items) <= MAX_ITEMS_BYTES + page.items.len() + 2);
        pages.push(page.items.into_iter().map(|item| item.id).collect());
        page_token = page.next_page_token;
        if page_token.is_none() {
            return pages;
        }
    }
}

#[test]
fn an_item_keeps_paths_and_drops_patches_to_fit() {
    let mut item = edit(120, &"p".repeat(MAX_FIELD_BYTES * 2));
    let size = item.fit();

    assert!(item.truncated);
    assert!(json_size(&item) < size && size <= MAX_ITEM_BYTES);
    let changes = &item.tool.as_ref().unwrap().changes;
    assert_eq!(changes.len(), MAX_ENTRIES);
    assert_eq!(changes[99].path, "src/99.rs");
    // The first changes keep their patch, the last ones lose it.
    assert_eq!(changes[0].patch.as_ref().unwrap().len(), MAX_FIELD_BYTES);
    assert!(changes[99].patch.is_none());
}

#[test]
fn an_item_of_long_paths_still_fits() {
    let mut item = edit(100, "");
    for change in &mut item.tool.as_mut().unwrap().changes {
        // Control characters serialize to six bytes each.
        change.path = "\u{1}".repeat(MAX_FIELD_BYTES);
        change.old_path = Some("é".repeat(MAX_FIELD_BYTES));
    }
    assert!(item.fit() <= MAX_ITEM_BYTES);
    assert!(json_size(&item) <= MAX_ITEM_BYTES);
    assert_eq!(item.tool.unwrap().changes.len(), 100);
}

#[test]
fn oversized_input_becomes_the_start_of_its_json_text() {
    let mut item = edit(0, "");
    let input = serde_json::json!({ "command": "y".repeat(MAX_FIELD_BYTES) });
    item.tool.as_mut().unwrap().input = Some(input);
    item.fit();
    let Some(Value::String(start)) = item.tool.unwrap().input else {
        panic!("input was not replaced by text");
    };
    assert_eq!(start.len(), MAX_FIELD_BYTES);
    assert!(start.starts_with(r#"{"command":"yyy"#));
}

#[test]
fn an_item_within_bounds_is_unchanged() {
    let mut item = text("a", 10);
    let before = item.clone();
    item.fit();
    assert_eq!(item, before);
}

#[test]
fn pages_split_records_without_skipping_or_repeating() {
    let records = [
        ("r3", vec![text("a", 1), text("b", 1), text("c", 1)]),
        ("skipped", vec![]),
        ("r1", vec![text("d", 1), text("e", 1)]),
    ];
    assert_eq!(
        read_all(&records, 2),
        [vec!["c", "b"], vec!["a", "e"], vec!["d"]]
    );
    assert_eq!(read_all(&records, 5), [vec!["c", "b", "a", "e", "d"]]);
}

#[test]
fn large_items_end_a_page_early_and_all_arrive_once() {
    let big = |id: &str| {
        let mut item = edit(7, &"p".repeat(MAX_FIELD_BYTES));
        item.id = id.into();
        item
    };
    let ids: Vec<String> = (0..200).map(|n| format!("i{n}")).collect();
    let records: Vec<(&str, Vec<AgentItem>)> = ids
        .chunks(10)
        .map(|chunk| (chunk[0].as_str(), chunk.iter().map(|id| big(id)).collect()))
        .collect();
    let pages = read_all(&records, 100);
    assert!(pages.len() > 1);
    let read: Vec<String> = pages.concat();
    let expected: Vec<String> = ids
        .chunks(10)
        .flat_map(|chunk| chunk.iter().rev().cloned())
        .collect();
    assert_eq!(read, expected);
}

#[test]
fn a_record_that_grows_between_pages_repeats_nothing() {
    let options = |page_token| AgentPageOptions {
        page_size: Some(2),
        page_token,
    };
    let mut first = PageBuilder::new(&options(None)).unwrap();
    first.offer(None, "r", vec![text("a", 1), text("b", 1), text("c", 1)]);
    let first = first.finish(false).unwrap();

    let mut second = PageBuilder::new(&options(first.next_page_token)).unwrap();
    second.offer(None, "newer", vec![text("z", 1)]);
    let grown = vec![text("a", 1), text("b", 1), text("c", 1), text("d", 1)];
    second.offer(None, "r", grown);
    let second = second.finish(false).unwrap();
    assert_eq!(second.items[0].id, "a");
    assert_eq!(second.items.len(), 1);
    assert!(second.next_page_token.is_none());
}

#[test]
fn long_ids_stay_distinct_and_page_on() {
    // Tool call IDs come from the model provider, and records from the Box.
    let long = |end: &str| format!("{}{end}", "x".repeat(MAX_FIELD_BYTES));
    let records: Vec<(String, Vec<AgentItem>)> = ["a", "b", "c"]
        .iter()
        .map(|end| (long(end), vec![text(&long(end), 1)]))
        .collect();
    let records: Vec<(&str, Vec<AgentItem>)> = records
        .iter()
        .map(|(id, items)| (id.as_str(), items.clone()))
        .collect();
    let ids = read_all(&records, 1).concat();
    let distinct: HashSet<&String> = ids.iter().collect();
    assert_eq!(distinct.len(), 3);
    assert!(ids.iter().all(|id| id.len() <= 1024));

    // References to a long ID change with it.
    let mut child = text(&long("b"), 1);
    child.turn_id = Some(long("a"));
    child.parent_id = Some(long("a"));
    child.fit();
    assert_eq!(child.turn_id.as_ref(), Some(&ids[0]));
    assert_eq!(child.parent_id.as_ref(), Some(&ids[0]));
}

#[test]
fn bad_paging_is_refused() {
    let refused = |page_size, page_token: Option<&str>| {
        PageBuilder::new(&AgentPageOptions {
            page_size,
            page_token: page_token.map(str::to_owned),
        })
        .is_err_and(|error| matches!(error, BoxliteError::InvalidArgument(_)))
    };
    assert!(refused(Some(0), None));
    assert!(refused(Some(101), None));
    assert!(refused(None, Some("not a token")));
    assert!(refused(None, Some(&"A".repeat(9000))));
    assert!(!refused(Some(100), None));

    // A token whose record is gone cannot silently restart or end the list.
    let token = Position {
        cursor: None,
        record: "gone".into(),
        remaining: 0,
        listed_turn: None,
    }
    .encode();
    let mut page = PageBuilder::new(&AgentPageOptions {
        page_size: None,
        page_token: Some(token),
    })
    .unwrap();
    page.offer(None, "other", vec![text("a", 1)]);
    assert!(matches!(
        page.finish(false),
        Err(BoxliteError::InvalidArgument(_))
    ));
}

#[test]
fn only_unfinished_items_of_ended_turns_fail() {
    let item = |id: &str, turn: Option<&str>, status| AgentItem {
        turn_id: turn.map(str::to_owned),
        ..AgentItem::new(id.into(), AgentItemKind::ToolCall, status)
    };
    let mut page = AgentItemPage {
        items: vec![
            item("live", Some("t2"), AgentItemStatus::InProgress),
            item("cut", Some("t1"), AgentItemStatus::Pending),
            item("done", Some("t1"), AgentItemStatus::Completed),
            item("unknown", None, AgentItemStatus::InProgress),
        ],
        turns: Vec::new(),
        next_page_token: None,
    };
    assert_eq!(
        page.unfinished_turns(),
        HashSet::from(["t1".to_owned(), "t2".to_owned()])
    );
    page.fail_unfinished(&HashSet::from(["t1".to_owned()]));
    let statuses: Vec<_> = page.items.iter().map(|item| item.status).collect();
    assert_eq!(
        statuses,
        [
            AgentItemStatus::InProgress,
            AgentItemStatus::Failed,
            AgentItemStatus::Completed,
            AgentItemStatus::InProgress,
        ]
    );
}

#[test]
fn the_largest_page_stays_within_its_bound() {
    // Every string needs escapes, which take six bytes each.
    let hostile = |bytes: usize| "\u{1}".repeat(bytes);
    let id = |n: usize| format!("{n:03}{}", hostile(MAX_ID_BYTES - 3));
    let mut page = PageBuilder::new(&AgentPageOptions {
        page_size: Some(MAX_PAGE_SIZE),
        page_token: None,
    })
    .unwrap();
    for n in 0..200 {
        let mut item = text(&n.to_string(), 0);
        item.turn_id = Some(id(n));
        page.offer(Some(&"c".repeat(MAX_CURSOR_BYTES)), &id(n), vec![item]);
    }
    let mut page = page.finish(true).unwrap();
    assert_eq!(page.turns.len(), 100);
    for turn in &mut page.turns {
        turn.settle(AgentTurnStatus::Failed, Some(&hostile(1 << 20)));
        assert!(!turn.error.as_ref().unwrap().is_empty());
        assert!(json_size(&turn.error) <= MAX_TURN_ERROR_BYTES);
    }
    page.turns[0].settle(AgentTurnStatus::Failed, Some(&"x".repeat(5000)));
    assert_eq!(json_size(&page.turns[0].error), MAX_TURN_ERROR_BYTES);
    let waiting = hostile(1 << 20);
    page.list_queued(std::iter::repeat_n(("msg", waiting.as_str()), 1000));
    assert!(page.turns.len() > 100, "the next message is always listed");
    assert!(json_size(&page) <= MAX_PAGE_BYTES);

    // A full first item page still leaves room for the rest.
    let mut page = PageBuilder::new(&Default::default()).unwrap();
    for n in 0..50 {
        page.offer(None, &n.to_string(), vec![text(&n.to_string(), 60_000)]);
    }
    let page = page.finish(true).unwrap();
    assert!(json_size(&page.items) <= MAX_ITEMS_BYTES);
}

#[test]
fn the_messages_next_to_run_are_listed_newest_first() {
    let ids: Vec<String> = (0..150).map(|n| n.to_string()).collect();
    let mut page = AgentItemPage {
        items: Vec::new(),
        turns: vec![AgentTurnSummary::new(
            "running".into(),
            AgentTurnStatus::Running,
        )],
        next_page_token: None,
    };
    page.list_queued(ids.iter().map(|id| (id.as_str(), "hi")));
    assert_eq!(page.turns.len(), MAX_QUEUED + 1);
    assert_eq!(page.turns[0].id, "99");
    assert_eq!(page.turns[MAX_QUEUED - 1].id, "0");
    assert_eq!(page.turns[MAX_QUEUED].id, "running");
}

#[test]
fn a_token_from_before_turns_were_listed_continues() {
    let token = URL_SAFE_NO_PAD.encode(r#"{"c":null,"r":"r1","n":0}"#);
    let mut page = PageBuilder::new(&AgentPageOptions {
        page_size: None,
        page_token: Some(token),
    })
    .unwrap();
    page.offer(None, "r1", vec![text("b", 1)]);
    page.offer(None, "r0", vec![text("a", 1)]);
    let page = page.finish(false).unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, "a");
}

#[test]
fn a_page_from_a_server_without_turns_reads_as_none() {
    let page = r#"{"items":[],"next_page_token":null}"#;
    let page: AgentItemPage = serde_json::from_str(page).unwrap();
    assert!(page.turns.is_empty());
}
